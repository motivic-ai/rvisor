//! Acceptance tests for package V0: the first Vivid machine.
//!
//! Library acceptance tests: each name is a required behaviour, the body is yours to write against
//! the API you design. Tests that need `/dev/kvm` or the guest fixture skip with a printed reason
//! when it is absent. See `AGENTS.md` in this crate.

#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rvisor_kernel_core::Host;
use rvisor_kernel_platform::{BackingRegistry, GuestRam, LinuxHost};
use rvisor_vivid::block::{
    self, BLOCK_DEVICE_ID, Block, FileBlockBackend, VIRTIO_BLK_F_FLUSH, VIRTIO_BLK_F_RO,
    VIRTIO_BLK_F_SEG_MAX, VIRTIO_BLK_ID_BYTES, VIRTIO_BLK_S_IOERR, VIRTIO_BLK_S_OK,
    VIRTIO_BLK_S_UNSUPP, VIRTIO_BLK_T_FLUSH, VIRTIO_BLK_T_GET_ID, VIRTIO_BLK_T_IN,
    VIRTIO_BLK_T_OUT, VIRTIO_ID_BLOCK,
};
use rvisor_vivid::console::{self, Console, RX_QUEUE, TX_QUEUE, VIRTIO_ID_CONSOLE};
use rvisor_vivid::mmio::{
    INTERRUPT_CONFIG, INTERRUPT_VRING, REG_CONFIG, REG_CONFIG_GENERATION, REG_DEVICE_FEATURES,
    REG_DEVICE_FEATURES_SEL, REG_DEVICE_ID, REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL,
    REG_INTERRUPT_ACK, REG_INTERRUPT_STATUS, REG_MAGIC_VALUE, REG_QUEUE_DESC_HIGH,
    REG_QUEUE_DESC_LOW, REG_QUEUE_DEVICE_HIGH, REG_QUEUE_DEVICE_LOW, REG_QUEUE_DRIVER_HIGH,
    REG_QUEUE_DRIVER_LOW, REG_QUEUE_NOTIFY, REG_QUEUE_NUM, REG_QUEUE_NUM_MAX, REG_QUEUE_READY,
    REG_QUEUE_SEL, REG_STATUS, REG_VENDOR_ID, REG_VERSION, STATUS_ACKNOWLEDGE,
    STATUS_DEVICE_NEEDS_RESET, STATUS_DRIVER, STATUS_DRIVER_OK, STATUS_FAILED, STATUS_FEATURES_OK,
    VIRTIO_F_VERSION_1, VIRTIO_MMIO_MAGIC, VIRTIO_MMIO_VENDOR_ID, VIRTIO_MMIO_VERSION,
    VIRTIO_RING_F_EVENT_IDX, VIRTIO_RING_F_INDIRECT_DESC,
};
use rvisor_vivid::queue::{
    VIRTQ_AVAIL_F_NO_INTERRUPT, VIRTQ_DESC_F_INDIRECT, VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE,
};
use rvisor_vivid::{
    Error, GuestAddress, GuestMemory, Interrupt, MmioTransport, Queue, VirtioDevice,
};

const RAM_BASE: u64 = 0x1000_0000;
const RAM_SIZE: usize = 256 * 1024;
const ECHO_DEVICE_TYPE: u32 = 0x20;
const ECHO_FEAT_LOW: u64 = 1 << 5;
const ECHO_FEAT_HIGH: u64 = 1 << 50;
const ECHO_OP_COPY: u32 = 1;

struct TestIrq {
    used: AtomicUsize,
    config: AtomicUsize,
}

impl TestIrq {
    fn new() -> Self {
        Self {
            used: AtomicUsize::new(0),
            config: AtomicUsize::new(0),
        }
    }

    fn used_count(&self) -> usize {
        self.used.load(Ordering::Acquire)
    }

    fn config_count(&self) -> usize {
        self.config.load(Ordering::Acquire)
    }
}

impl Interrupt for TestIrq {
    fn signal_used_queue(&self) {
        self.used.fetch_add(1, Ordering::AcqRel);
    }

    fn signal_config_change(&self) {
        self.config.fetch_add(1, Ordering::AcqRel);
    }
}

#[derive(Default)]
struct EchoStats {
    activated_features: Option<u64>,
    activate_count: usize,
    reset_count: usize,
    notify_count: usize,
    completed_requests: usize,
    rejected_headers: usize,
    total_bytes_copied: u64,
    fail_activate: bool,
    config: [u8; 32],
}

struct EchoDevice {
    features: u64,
    queue_max_sizes: Vec<u16>,
    max_readable: u64,
    max_writable: u64,
    stats: Arc<Mutex<EchoStats>>,
}

impl EchoDevice {
    fn new(
        features: u64,
        queue_max_sizes: Vec<u16>,
        max_readable: u64,
        max_writable: u64,
    ) -> (Self, Arc<Mutex<EchoStats>>) {
        let stats = Arc::new(Mutex::new(EchoStats::default()));
        (
            Self {
                features,
                queue_max_sizes,
                max_readable,
                max_writable,
                stats: Arc::clone(&stats),
            },
            stats,
        )
    }
}

impl VirtioDevice for EchoDevice {
    fn device_type(&self) -> u32 {
        ECHO_DEVICE_TYPE
    }

    fn features(&self) -> u64 {
        self.features
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.queue_max_sizes
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let st = self.stats.lock().expect("stats lock");
        for (i, dst) in data.iter_mut().enumerate() {
            let pos = offset
                .checked_add(i as u64)
                .and_then(|v| usize::try_from(v).ok());
            *dst = pos.and_then(|p| st.config.get(p).copied()).unwrap_or(0);
        }
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        let mut st = self.stats.lock().expect("stats lock");
        for (i, &src) in data.iter().enumerate() {
            if let Some(slot) = offset
                .checked_add(i as u64)
                .and_then(|v| usize::try_from(v).ok())
                .and_then(|p| st.config.get_mut(p))
            {
                *slot = src;
            }
        }
    }

    fn activate(&mut self, features: u64) -> Result<(), Error> {
        let mut st = self.stats.lock().expect("stats lock");
        if st.fail_activate {
            return Err(Error::Device("activate refused"));
        }
        st.activated_features = Some(features);
        st.activate_count += 1;
        Ok(())
    }

    fn queue_notify(
        &mut self,
        queue: usize,
        queues: &mut [Queue],
        mem: &GuestMemory,
        irq: &dyn Interrupt,
    ) -> Result<bool, Error> {
        {
            let mut st = self.stats.lock().expect("stats lock");
            st.notify_count += 1;
        }
        let Some(q) = queues.get_mut(queue) else {
            return Ok(false);
        };
        let q_size = usize::from(q.size());
        let mut pushed = false;

        while let Some(chain) = q.pop(mem, self.max_readable, self.max_writable)? {
            assert!(chain.readable.capacity() <= q_size);
            assert!(chain.writable.capacity() <= q_size);
            assert!(chain.readable.len() + chain.writable.len() <= q_size);

            let mut total_readable: u64 = 0;
            for b in &chain.readable {
                assert!(b.len > 0);
                assert!(mem.check_range(b.addr, u64::from(b.len)).is_ok());
                total_readable = total_readable
                    .checked_add(u64::from(b.len))
                    .expect("readable sum");
            }
            assert!(total_readable <= self.max_readable);

            let mut total_writable: u64 = 0;
            for b in &chain.writable {
                assert!(b.len > 0);
                assert!(mem.check_range(b.addr, u64::from(b.len)).is_ok());
                total_writable = total_writable
                    .checked_add(u64::from(b.len))
                    .expect("writable sum");
            }
            assert!(total_writable <= self.max_writable);

            // Copy all readable bytes ONCE into a host-local buffer.
            let mut host_in = vec![0u8; usize::try_from(total_readable).expect("usize")];
            let mut pos = 0usize;
            for b in &chain.readable {
                let n = b.len as usize;
                mem.read(b.addr, &mut host_in[pos..pos + n])?;
                pos += n;
            }
            assert_eq!(pos, host_in.len());

            // Validate framed request header ONLY from the single host-local copy.
            let written_len: u32 = if host_in.len() >= 8 {
                let op = u32::from_le_bytes([host_in[0], host_in[1], host_in[2], host_in[3]]);
                let declared_len =
                    u32::from_le_bytes([host_in[4], host_in[5], host_in[6], host_in[7]]);
                let payload = &host_in[8..];
                if op == ECHO_OP_COPY
                    && usize::try_from(declared_len).ok() == Some(payload.len())
                    && u64::from(declared_len) <= total_writable
                {
                    let mut rem = payload;
                    for wb in &chain.writable {
                        if rem.is_empty() {
                            break;
                        }
                        let take = rem.len().min(wb.len as usize);
                        mem.write(wb.addr, &rem[..take])?;
                        rem = &rem[take..];
                    }
                    assert!(rem.is_empty());
                    let mut st = self.stats.lock().expect("stats lock");
                    st.completed_requests += 1;
                    st.total_bytes_copied += u64::from(declared_len);
                    declared_len
                } else {
                    let mut st = self.stats.lock().expect("stats lock");
                    st.rejected_headers += 1;
                    0
                }
            } else {
                let mut st = self.stats.lock().expect("stats lock");
                st.rejected_headers += 1;
                0
            };

            assert!(u64::from(written_len) <= total_writable);
            q.push_used(mem, chain.head, written_len)?;
            pushed = true;
        }

        if pushed && q.needs_notification(mem)? {
            irq.signal_used_queue();
        }
        Ok(false)
    }

    fn reset(&mut self) {
        let mut st = self.stats.lock().expect("stats lock");
        st.activated_features = None;
        st.reset_count += 1;
        st.config.fill(0);
    }
}

fn alloc_guest_ram(bytes: usize) -> Arc<GuestRam> {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(bytes).expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
    host.release_region(region.id).expect("release_region");
    Arc::new(ram)
}

fn make_guest_memory(bytes: usize) -> GuestMemory {
    let ram = alloc_guest_ram(bytes);
    GuestMemory::new([(GuestAddress(RAM_BASE), ram)]).expect("GuestMemory::new")
}

fn mmio_read_u32(t: &mut MmioTransport, offset: u64) -> u32 {
    let mut buf = [0u8; 4];
    t.read(offset, &mut buf);
    u32::from_le_bytes(buf)
}

fn mmio_write_u32(
    t: &mut MmioTransport,
    offset: u64,
    val: u32,
    mem: &GuestMemory,
    irq: &dyn Interrupt,
) {
    t.write(offset, &val.to_le_bytes(), mem, irq);
}

fn write_desc(
    mem: &GuestMemory,
    desc_table: u64,
    index: u16,
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
) {
    let mut raw = [0u8; 16];
    raw[0..8].copy_from_slice(&addr.to_le_bytes());
    raw[8..12].copy_from_slice(&len.to_le_bytes());
    raw[12..14].copy_from_slice(&flags.to_le_bytes());
    raw[14..16].copy_from_slice(&next.to_le_bytes());
    mem.write(GuestAddress(desc_table + u64::from(index) * 16), &raw)
        .expect("write desc");
}

struct QueueLayout {
    size: u16,
    desc: u64,
    avail: u64,
    used: u64,
}

fn configure_queue(
    t: &mut MmioTransport,
    mem: &GuestMemory,
    irq: &dyn Interrupt,
    q_idx: u32,
    layout: &QueueLayout,
) {
    mmio_write_u32(t, REG_QUEUE_SEL, q_idx, mem, irq);
    mmio_write_u32(t, REG_QUEUE_NUM, u32::from(layout.size), mem, irq);
    mmio_write_u32(t, REG_QUEUE_DESC_LOW, layout.desc as u32, mem, irq);
    mmio_write_u32(t, REG_QUEUE_DESC_HIGH, (layout.desc >> 32) as u32, mem, irq);
    mmio_write_u32(t, REG_QUEUE_DRIVER_LOW, layout.avail as u32, mem, irq);
    mmio_write_u32(
        t,
        REG_QUEUE_DRIVER_HIGH,
        (layout.avail >> 32) as u32,
        mem,
        irq,
    );
    mmio_write_u32(t, REG_QUEUE_DEVICE_LOW, layout.used as u32, mem, irq);
    mmio_write_u32(
        t,
        REG_QUEUE_DEVICE_HIGH,
        (layout.used >> 32) as u32,
        mem,
        irq,
    );
    mmio_write_u32(t, REG_QUEUE_READY, 1, mem, irq);
}

fn bring_up_device(
    t: &mut MmioTransport,
    mem: &GuestMemory,
    irq: &dyn Interrupt,
    features: u64,
    queues: &[QueueLayout],
) {
    mmio_write_u32(t, REG_STATUS, 0, mem, irq);
    mmio_write_u32(t, REG_STATUS, STATUS_ACKNOWLEDGE, mem, irq);
    mmio_write_u32(t, REG_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER, mem, irq);

    mmio_write_u32(t, REG_DRIVER_FEATURES_SEL, 0, mem, irq);
    mmio_write_u32(t, REG_DRIVER_FEATURES, features as u32, mem, irq);
    mmio_write_u32(t, REG_DRIVER_FEATURES_SEL, 1, mem, irq);
    mmio_write_u32(t, REG_DRIVER_FEATURES, (features >> 32) as u32, mem, irq);

    mmio_write_u32(
        t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        mem,
        irq,
    );
    assert_eq!(
        mmio_read_u32(t, REG_STATUS),
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK
    );

    for (idx, layout) in queues.iter().enumerate() {
        configure_queue(t, mem, irq, idx as u32, layout);
        assert_eq!(mmio_read_u32(t, REG_QUEUE_READY), 1);
    }

    mmio_write_u32(
        t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        mem,
        irq,
    );
    assert_eq!(
        mmio_read_u32(t, REG_STATUS),
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK
    );
}

/// A driver that follows the virtio-mmio register protocol reaches `DRIVER_OK` with the features
/// and queue addresses it negotiated, and a device reset returns every register to its initial value.
#[test]
fn virtio_mmio_transport_negotiates_features_and_queues_and_resets() {
    let mem = make_guest_memory(RAM_SIZE);
    let irq = TestIrq::new();
    let (dev, stats) = EchoDevice::new(
        ECHO_FEAT_LOW | ECHO_FEAT_HIGH | VIRTIO_RING_F_INDIRECT_DESC | VIRTIO_RING_F_EVENT_IDX,
        vec![16, 32],
        4096,
        4096,
    );
    let mut t = MmioTransport::new(Box::new(dev)).expect("MmioTransport::new");

    // Verify initial identification and control registers.
    assert_eq!(mmio_read_u32(&mut t, REG_MAGIC_VALUE), VIRTIO_MMIO_MAGIC);
    assert_eq!(mmio_read_u32(&mut t, REG_VERSION), VIRTIO_MMIO_VERSION);
    assert_eq!(mmio_read_u32(&mut t, REG_DEVICE_ID), ECHO_DEVICE_TYPE);
    assert_eq!(mmio_read_u32(&mut t, REG_VENDOR_ID), VIRTIO_MMIO_VENDOR_ID);
    assert_eq!(mmio_read_u32(&mut t, REG_STATUS), 0);
    assert_eq!(mmio_read_u32(&mut t, REG_INTERRUPT_STATUS), 0);
    assert_eq!(mmio_read_u32(&mut t, REG_CONFIG_GENERATION), 0);

    // Device features: transport adds VIRTIO_F_VERSION_1 and strips INDIRECT/EVENT_IDX.
    mmio_write_u32(&mut t, REG_DEVICE_FEATURES_SEL, 0, &mem, &irq);
    assert_eq!(
        mmio_read_u32(&mut t, REG_DEVICE_FEATURES),
        ECHO_FEAT_LOW as u32
    );
    mmio_write_u32(&mut t, REG_DEVICE_FEATURES_SEL, 1, &mem, &irq);
    assert_eq!(
        mmio_read_u32(&mut t, REG_DEVICE_FEATURES),
        ((ECHO_FEAT_HIGH | VIRTIO_F_VERSION_1) >> 32) as u32
    );
    mmio_write_u32(&mut t, REG_DEVICE_FEATURES_SEL, 2, &mem, &irq);
    assert_eq!(mmio_read_u32(&mut t, REG_DEVICE_FEATURES), 0);

    // Queue discovery before setup.
    mmio_write_u32(&mut t, REG_QUEUE_SEL, 0, &mem, &irq);
    assert_eq!(mmio_read_u32(&mut t, REG_QUEUE_NUM_MAX), 16);
    assert_eq!(mmio_read_u32(&mut t, REG_QUEUE_READY), 0);
    mmio_write_u32(&mut t, REG_QUEUE_SEL, 1, &mem, &irq);
    assert_eq!(mmio_read_u32(&mut t, REG_QUEUE_NUM_MAX), 32);
    assert_eq!(mmio_read_u32(&mut t, REG_QUEUE_READY), 0);

    let q0 = QueueLayout {
        size: 16,
        desc: RAM_BASE + 0x1000,
        avail: RAM_BASE + 0x2000,
        used: RAM_BASE + 0x3000,
    };
    let q1 = QueueLayout {
        size: 32,
        desc: RAM_BASE + 0x4000,
        avail: RAM_BASE + 0x5000,
        used: RAM_BASE + 0x6000,
    };
    let negotiated = ECHO_FEAT_LOW | ECHO_FEAT_HIGH | VIRTIO_F_VERSION_1;
    bring_up_device(&mut t, &mem, &irq, negotiated, &[q0, q1]);

    assert!(t.is_active());
    assert_eq!(t.negotiated_features(), negotiated);
    assert_eq!(
        stats.lock().expect("stats").activated_features,
        Some(negotiated)
    );
    assert_eq!(t.queues()[0].desc_table(), GuestAddress(RAM_BASE + 0x1000));
    assert_eq!(t.queues()[0].avail_ring(), GuestAddress(RAM_BASE + 0x2000));
    assert_eq!(t.queues()[0].used_ring(), GuestAddress(RAM_BASE + 0x3000));
    assert_eq!(t.queues()[0].size(), 16);
    assert_eq!(t.queues()[1].size(), 32);

    // Device configuration space accepts arbitrary widths starting at 0x100.
    t.write(REG_CONFIG, &[0x11], &mem, &irq);
    t.write(REG_CONFIG + 2, &[0x22, 0x33], &mem, &irq);
    t.write(REG_CONFIG + 8, &[1, 2, 3, 4, 5, 6, 7, 8], &mem, &irq);
    let mut cfg1 = [0u8; 1];
    let mut cfg2 = [0u8; 2];
    let mut cfg8 = [0u8; 8];
    t.read(REG_CONFIG, &mut cfg1);
    t.read(REG_CONFIG + 2, &mut cfg2);
    t.read(REG_CONFIG + 8, &mut cfg8);
    assert_eq!(cfg1, [0x11]);
    assert_eq!(cfg2, [0x22, 0x33]);
    assert_eq!(cfg8, [1, 2, 3, 4, 5, 6, 7, 8]);

    // Submit a framed echo request on queue 0 across 2 readable + 1 writable descriptors.
    let req_hdr_addr = RAM_BASE + 0x1_0000;
    let req_pay_addr = RAM_BASE + 0x1_0100;
    let resp_addr = RAM_BASE + 0x1_0200;
    let payload = b"hello vivid virtio-mmio";
    let mut hdr = [0u8; 8];
    hdr[0..4].copy_from_slice(&ECHO_OP_COPY.to_le_bytes());
    hdr[4..8].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    mem.write(GuestAddress(req_hdr_addr), &hdr).expect("hdr");
    mem.write(GuestAddress(req_pay_addr), payload)
        .expect("payload");

    write_desc(
        &mem,
        RAM_BASE + 0x1000,
        0,
        req_hdr_addr,
        8,
        VIRTQ_DESC_F_NEXT,
        1,
    );
    write_desc(
        &mem,
        RAM_BASE + 0x1000,
        1,
        req_pay_addr,
        payload.len() as u32,
        VIRTQ_DESC_F_NEXT,
        2,
    );
    write_desc(
        &mem,
        RAM_BASE + 0x1000,
        2,
        resp_addr,
        64,
        VIRTQ_DESC_F_WRITE,
        0,
    );
    mem.store_u16(GuestAddress(RAM_BASE + 0x2000 + 4), 0, Ordering::Relaxed)
        .expect("avail ring[0]");
    mem.store_u16(GuestAddress(RAM_BASE + 0x2000 + 2), 1, Ordering::Release)
        .expect("avail.idx = 1");

    mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);

    assert_eq!(mmio_read_u32(&mut t, REG_INTERRUPT_STATUS), INTERRUPT_VRING);
    assert_eq!(irq.used_count(), 1);
    assert_eq!(
        mem.load_u16(GuestAddress(RAM_BASE + 0x3000 + 2), Ordering::Acquire),
        Ok(1)
    );
    assert_eq!(
        mem.load_u32(GuestAddress(RAM_BASE + 0x3000 + 4), Ordering::Relaxed),
        Ok(0)
    );
    assert_eq!(
        mem.load_u32(GuestAddress(RAM_BASE + 0x3000 + 8), Ordering::Relaxed),
        Ok(payload.len() as u32)
    );
    let mut echoed = vec![0u8; payload.len()];
    mem.read(GuestAddress(resp_addr), &mut echoed)
        .expect("read response");
    assert_eq!(echoed.as_slice(), payload);

    // Acknowledge interrupt.
    mmio_write_u32(&mut t, REG_INTERRUPT_ACK, INTERRUPT_VRING, &mem, &irq);
    assert_eq!(mmio_read_u32(&mut t, REG_INTERRUPT_STATUS), 0);

    // Verify VIRTQ_AVAIL_F_NO_INTERRUPT suppresses interrupt signaling.
    mem.store_u16(
        GuestAddress(RAM_BASE + 0x2000),
        VIRTQ_AVAIL_F_NO_INTERRUPT,
        Ordering::Release,
    )
    .expect("set no_interrupt");
    mem.store_u16(GuestAddress(RAM_BASE + 0x2000 + 6), 0, Ordering::Relaxed)
        .expect("avail ring[1]");
    mem.store_u16(GuestAddress(RAM_BASE + 0x2000 + 2), 2, Ordering::Release)
        .expect("avail.idx = 2");
    mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
    assert_eq!(irq.used_count(), 1);
    assert_eq!(mmio_read_u32(&mut t, REG_INTERRUPT_STATUS), 0);
    assert_eq!(
        mem.load_u16(GuestAddress(RAM_BASE + 0x3000 + 2), Ordering::Acquire),
        Ok(2)
    );

    // Raise an interrupt before reset so we can verify reset clears InterruptStatus too.
    mem.store_u16(GuestAddress(RAM_BASE + 0x2000), 0, Ordering::Release)
        .expect("clear no_interrupt");
    mem.store_u16(GuestAddress(RAM_BASE + 0x2000 + 8), 0, Ordering::Relaxed)
        .expect("avail ring[2]");
    mem.store_u16(GuestAddress(RAM_BASE + 0x2000 + 2), 3, Ordering::Release)
        .expect("avail.idx = 3");
    mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
    assert_eq!(mmio_read_u32(&mut t, REG_INTERRUPT_STATUS), INTERRUPT_VRING);

    // Reset: writing 0 to Status returns every register, queue, and device to initial state.
    mmio_write_u32(&mut t, REG_STATUS, 0, &mem, &irq);
    assert!(!t.is_active());
    assert_eq!(mmio_read_u32(&mut t, REG_STATUS), 0);
    assert_eq!(mmio_read_u32(&mut t, REG_INTERRUPT_STATUS), 0);
    assert_eq!(t.negotiated_features(), 0);
    // DeviceFeaturesSel reset to 0, QueueSel reset to 0.
    assert_eq!(
        mmio_read_u32(&mut t, REG_DEVICE_FEATURES),
        ECHO_FEAT_LOW as u32
    );
    assert_eq!(mmio_read_u32(&mut t, REG_QUEUE_NUM_MAX), 16);
    assert_eq!(mmio_read_u32(&mut t, REG_QUEUE_READY), 0);
    mmio_write_u32(&mut t, REG_QUEUE_SEL, 1, &mem, &irq);
    assert_eq!(mmio_read_u32(&mut t, REG_QUEUE_READY), 0);
    for q in t.queues() {
        assert!(!q.is_ready());
        assert_eq!(q.size(), 0);
        assert_eq!(q.desc_table(), GuestAddress(0));
        assert_eq!(q.avail_ring(), GuestAddress(0));
        assert_eq!(q.used_ring(), GuestAddress(0));
    }
    let st = stats.lock().expect("stats");
    assert_eq!(st.activated_features, None);
    assert_eq!(st.reset_count, 2); // initial reset in bring_up_device + explicit reset
    assert_eq!(st.config, [0u8; 32]);
}

/// Descriptor chains that loop, exceed the queue size, point outside guest RAM or overflow an
/// address are refused with an error. The monitor never panics and never touches memory outside
/// the guest's RAM, whatever the guest writes to a queue or a register.
#[test]
fn virtqueue_refuses_malformed_descriptor_chains_without_panicking() {
    // Two disjoint RAM regions to test holes and cross-region spans.
    let ram0 = alloc_guest_ram(64 * 1024);
    let ram1 = alloc_guest_ram(64 * 1024);
    let region0_base = RAM_BASE;
    let region1_base = RAM_BASE + 0x2_0000; // 64 KiB hole between region 0 and region 1
    let mem = GuestMemory::new([
        (GuestAddress(region0_base), ram0),
        (GuestAddress(region1_base), ram1),
    ])
    .expect("GuestMemory::new");

    let desc_addr = region0_base + 0x1000;
    let avail_addr = region0_base + 0x2000;
    let used_addr = region0_base + 0x3000;
    let data_addr = region0_base + 0x4000;

    let fresh_queue = |mem: &GuestMemory| -> Queue {
        mem.write(GuestAddress(desc_addr), &[0u8; 16 * 8])
            .expect("zero desc");
        mem.write(GuestAddress(avail_addr), &[0u8; 6 + 2 * 8])
            .expect("zero avail");
        mem.write(GuestAddress(used_addr), &[0u8; 6 + 8 * 8])
            .expect("zero used");
        let mut q = Queue::new(8).expect("Queue::new");
        q.set_size(8);
        q.set_desc_table(GuestAddress(desc_addr));
        q.set_avail_ring(GuestAddress(avail_addr));
        q.set_used_ring(GuestAddress(used_addr));
        q.try_set_ready(mem).expect("try_set_ready");
        q
    };

    let submit = |mem: &GuestMemory, head: u16, avail_idx: u16| {
        mem.store_u16(GuestAddress(avail_addr + 4), head, Ordering::Relaxed)
            .expect("avail ring[0]");
        mem.store_u16(GuestAddress(avail_addr + 2), avail_idx, Ordering::Release)
            .expect("avail.idx");
    };

    // 1. Self-loop (0 -> 0).
    {
        let mut q = fresh_queue(&mem);
        write_desc(&mem, desc_addr, 0, data_addr, 64, VIRTQ_DESC_F_NEXT, 0);
        submit(&mem, 0, 1);
        assert_eq!(q.pop(&mem, 4096, 4096), Err(Error::ChainTooLong { max: 8 }));
        assert!(q.is_faulted());
        // Sticky fault: even after fixing the descriptor, pop still fails.
        write_desc(&mem, desc_addr, 0, data_addr, 64, 0, 0);
        assert_eq!(q.pop(&mem, 4096, 4096), Err(Error::QueueFaulted));
    }

    // 2. Multi-descriptor cycle (0 -> 1 -> 2 -> 0).
    {
        let mut q = fresh_queue(&mem);
        write_desc(&mem, desc_addr, 0, data_addr, 16, VIRTQ_DESC_F_NEXT, 1);
        write_desc(&mem, desc_addr, 1, data_addr + 16, 16, VIRTQ_DESC_F_NEXT, 2);
        write_desc(&mem, desc_addr, 2, data_addr + 32, 16, VIRTQ_DESC_F_NEXT, 0);
        submit(&mem, 0, 1);
        assert_eq!(q.pop(&mem, 4096, 4096), Err(Error::ChainTooLong { max: 8 }));
    }

    // 3. Descriptor index out of bounds (head >= size, and next >= size).
    {
        let mut q = fresh_queue(&mem);
        submit(&mem, 8, 1);
        assert_eq!(
            q.pop(&mem, 4096, 4096),
            Err(Error::DescriptorIndexOutOfBounds { index: 8, size: 8 })
        );
    }
    {
        let mut q = fresh_queue(&mem);
        write_desc(&mem, desc_addr, 0, data_addr, 16, VIRTQ_DESC_F_NEXT, 9);
        submit(&mem, 0, 1);
        assert_eq!(
            q.pop(&mem, 4096, 4096),
            Err(Error::DescriptorIndexOutOfBounds { index: 9, size: 8 })
        );
    }

    // 4. avail.idx advanced by more than queue size.
    {
        let mut q = fresh_queue(&mem);
        write_desc(&mem, desc_addr, 0, data_addr, 16, 0, 0);
        submit(&mem, 0, 9);
        assert_eq!(
            q.pop(&mem, 4096, 4096),
            Err(Error::AvailIndexOutOfBounds {
                avail_idx: 9,
                next_avail: 0,
                size: 8,
            })
        );
    }

    // 5. INDIRECT flag refused.
    {
        let mut q = fresh_queue(&mem);
        write_desc(&mem, desc_addr, 0, data_addr, 16, VIRTQ_DESC_F_INDIRECT, 0);
        submit(&mem, 0, 1);
        assert_eq!(
            q.pop(&mem, 4096, 4096),
            Err(Error::IndirectDescriptorUnsupported)
        );
    }

    // 6. Readable descriptor after writable descriptor refused.
    {
        let mut q = fresh_queue(&mem);
        write_desc(
            &mem,
            desc_addr,
            0,
            data_addr,
            16,
            VIRTQ_DESC_F_WRITE | VIRTQ_DESC_F_NEXT,
            1,
        );
        write_desc(&mem, desc_addr, 1, data_addr + 16, 16, 0, 0);
        submit(&mem, 0, 1);
        assert_eq!(
            q.pop(&mem, 4096, 4096),
            Err(Error::ReadAfterWriteDescriptor)
        );
    }

    // 7. Zero-length buffer refused.
    {
        let mut q = fresh_queue(&mem);
        write_desc(&mem, desc_addr, 0, data_addr, 0, 0, 0);
        submit(&mem, 0, 1);
        assert_eq!(q.pop(&mem, 4096, 4096), Err(Error::ZeroLengthDescriptor));
    }

    // 8. Buffer outside guest RAM (in the hole and past end of RAM).
    {
        let mut q = fresh_queue(&mem);
        write_desc(&mem, desc_addr, 0, region0_base + 0x1_0000, 16, 0, 0);
        submit(&mem, 0, 1);
        assert_eq!(
            q.pop(&mem, 4096, 4096),
            Err(Error::OutOfRange {
                addr: region0_base + 0x1_0000,
                len: 16,
            })
        );
    }
    {
        let mut q = fresh_queue(&mem);
        write_desc(&mem, desc_addr, 0, region0_base + 64 * 1024 - 8, 16, 0, 0);
        submit(&mem, 0, 1);
        assert_eq!(
            q.pop(&mem, 4096, 4096),
            Err(Error::OutOfRange {
                addr: region0_base + 64 * 1024 - 8,
                len: 16,
            })
        );
    }

    // 9. Address overflow (`addr + len` wraps u64::MAX).
    {
        let mut q = fresh_queue(&mem);
        write_desc(&mem, desc_addr, 0, u64::MAX - 7, 16, 0, 0);
        submit(&mem, 0, 1);
        assert_eq!(
            q.pop(&mem, 4096, 4096),
            Err(Error::AddressOverflow {
                addr: u64::MAX - 7,
                len: 16,
            })
        );
    }

    // 10. Total readable / writable length limit exceeded.
    {
        let mut q = fresh_queue(&mem);
        write_desc(&mem, desc_addr, 0, data_addr, 100, VIRTQ_DESC_F_NEXT, 1);
        write_desc(&mem, desc_addr, 1, data_addr + 100, 100, 0, 0);
        submit(&mem, 0, 1);
        assert_eq!(
            q.pop(&mem, 150, 4096),
            Err(Error::ChainLengthLimitExceeded {
                kind: "readable",
                total: 200,
                limit: 150,
            })
        );
    }
    {
        let mut q = fresh_queue(&mem);
        write_desc(
            &mem,
            desc_addr,
            0,
            data_addr,
            100,
            VIRTQ_DESC_F_WRITE | VIRTQ_DESC_F_NEXT,
            1,
        );
        write_desc(
            &mem,
            desc_addr,
            1,
            data_addr + 100,
            100,
            VIRTQ_DESC_F_WRITE,
            0,
        );
        submit(&mem, 0, 1);
        assert_eq!(
            q.pop(&mem, 4096, 150),
            Err(Error::ChainLengthLimitExceeded {
                kind: "writable",
                total: 200,
                limit: 150,
            })
        );
    }

    // 11. End-to-end through MmioTransport: malformed chain triggers DEVICE_NEEDS_RESET,
    // raises config change interrupt, and refuses all further notifications until reset.
    let irq = TestIrq::new();
    let (dev, stats) = EchoDevice::new(0, vec![8], 4096, 4096);
    let mut t = MmioTransport::new(Box::new(dev)).expect("MmioTransport::new");
    mem.write(GuestAddress(avail_addr), &[0u8; 6 + 2 * 8])
        .expect("zero avail");
    mem.write(GuestAddress(used_addr), &[0u8; 6 + 8 * 8])
        .expect("zero used");
    bring_up_device(
        &mut t,
        &mem,
        &irq,
        VIRTIO_F_VERSION_1,
        &[QueueLayout {
            size: 8,
            desc: desc_addr,
            avail: avail_addr,
            used: used_addr,
        }],
    );

    // Looping descriptor submitted via QueueNotify.
    write_desc(&mem, desc_addr, 0, data_addr, 64, VIRTQ_DESC_F_NEXT, 0);
    submit(&mem, 0, 1);
    mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);

    assert_ne!(
        mmio_read_u32(&mut t, REG_STATUS) & STATUS_DEVICE_NEEDS_RESET,
        0
    );
    assert!(!t.is_active());
    assert_ne!(
        mmio_read_u32(&mut t, REG_INTERRUPT_STATUS) & INTERRUPT_CONFIG,
        0
    );
    assert_eq!(irq.config_count(), 1);
    assert_eq!(stats.lock().expect("stats").notify_count, 1);

    // Further non-reset control writes (QueueNotify, non-zero Status) are ignored.
    write_desc(&mem, desc_addr, 0, data_addr, 64, 0, 0);
    mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
    mmio_write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        &mem,
        &irq,
    );
    assert_ne!(
        mmio_read_u32(&mut t, REG_STATUS) & STATUS_DEVICE_NEEDS_RESET,
        0
    );
    assert_ne!(
        mmio_read_u32(&mut t, REG_INTERRUPT_STATUS) & INTERRUPT_CONFIG,
        0
    );
    assert_eq!(stats.lock().expect("stats").notify_count, 1);

    // InterruptACK is honoured while halted so a level-triggered interrupt line can be cleared.
    mmio_write_u32(&mut t, REG_INTERRUPT_ACK, INTERRUPT_CONFIG, &mem, &irq);
    assert_eq!(mmio_read_u32(&mut t, REG_INTERRUPT_STATUS), 0);
    assert_ne!(
        mmio_read_u32(&mut t, REG_STATUS) & STATUS_DEVICE_NEEDS_RESET,
        0
    );
    assert!(!t.is_active());

    // Only Status = 0 resets the device.
    mmio_write_u32(&mut t, REG_STATUS, 0, &mem, &irq);
    assert_eq!(mmio_read_u32(&mut t, REG_STATUS), 0);
    assert_eq!(mmio_read_u32(&mut t, REG_INTERRUPT_STATUS), 0);
}

/// A second thread rewrites descriptors, ring indices and request headers while a device processes
/// them. Each request is handled as one consistent copy taken once: the device never acts on a
/// length, address or type that it did not validate.
#[test]
fn concurrent_guest_mutation_cannot_change_a_request_after_validation() {
    let deadline = Instant::now() + Duration::from_secs(15);
    let ram = alloc_guest_ram(RAM_SIZE);
    let mem = Arc::new(
        GuestMemory::new([(GuestAddress(RAM_BASE), Arc::clone(&ram))]).expect("GuestMemory::new"),
    );

    const Q_SIZE: u16 = 16;
    const DESC_ADDR: u64 = RAM_BASE + 0x1000;
    const AVAIL_ADDR: u64 = RAM_BASE + 0x2000;
    const USED_ADDR: u64 = RAM_BASE + 0x3000;
    const BUF_IN_A: u64 = RAM_BASE + 0x1_0000;
    const BUF_OUT_A: u64 = RAM_BASE + 0x1_1000;
    const BUF_IN_B: u64 = RAM_BASE + 0x1_2000;
    const BUF_OUT_B: u64 = RAM_BASE + 0x1_3000;

    // Seed payload bytes into both readable buffers.
    let mut frame_a = vec![0x41u8; 8 + 64];
    frame_a[0..4].copy_from_slice(&ECHO_OP_COPY.to_le_bytes());
    frame_a[4..8].copy_from_slice(&64u32.to_le_bytes());
    mem.write(GuestAddress(BUF_IN_A), &frame_a)
        .expect("write frame_a");

    let mut frame_b = vec![0x42u8; 8 + 128];
    frame_b[0..4].copy_from_slice(&ECHO_OP_COPY.to_le_bytes());
    frame_b[4..8].copy_from_slice(&128u32.to_le_bytes());
    mem.write(GuestAddress(BUF_IN_B), &frame_b)
        .expect("write frame_b");

    // Seed all descriptor pairs (even -> readable, odd -> writable).
    for pair in 0..(Q_SIZE / 2) {
        let d_in = pair * 2;
        let d_out = d_in + 1;
        write_desc(
            &mem,
            DESC_ADDR,
            d_in,
            BUF_IN_A,
            8 + 64,
            VIRTQ_DESC_F_NEXT,
            d_out,
        );
        write_desc(
            &mem,
            DESC_ADDR,
            d_out,
            BUF_OUT_A,
            256,
            VIRTQ_DESC_F_WRITE,
            0,
        );
    }

    let irq = TestIrq::new();
    let (dev, stats) = EchoDevice::new(0, vec![Q_SIZE], 512, 512);
    let mut t = MmioTransport::new(Box::new(dev)).expect("MmioTransport::new");
    let layout = QueueLayout {
        size: Q_SIZE,
        desc: DESC_ADDR,
        avail: AVAIL_ADDR,
        used: USED_ADDR,
    };
    bring_up_device(&mut t, &mem, &irq, VIRTIO_F_VERSION_1, &[layout]);

    struct StopOnDrop<'a>(&'a AtomicBool);

    impl Drop for StopOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    // Phase 1: mutator races valid descriptor fields and request headers in a tight loop while
    // the main thread submits and drains >= 5,000 chains through MmioTransport + EchoDevice.
    let stop_phase1 = AtomicBool::new(false);
    let iters_phase1 = AtomicU64::new(0);
    let mut next_driver_avail: u16 = 0;

    std::thread::scope(|s| {
        let stop_guard = StopOnDrop(&stop_phase1);
        let mem_m = Arc::clone(&mem);
        let stop_m = &stop_phase1;
        let iters_m = &iters_phase1;
        let mutator = s.spawn(move || {
            let mut tick: u64 = 0;
            while !stop_m.load(Ordering::Acquire) {
                let flip = (tick & 1) == 0;
                let pair = (tick as u16) % (Q_SIZE / 2);
                let d_in = pair * 2;
                let d_out = d_in + 1;

                // Race descriptor addr/len between two valid buffer sets (torn reads may produce
                // mixed or invalid descriptors, which Queue::pop must validate from its single copy).
                let (in_addr, in_len, out_addr, out_len) = if flip {
                    (BUF_IN_A, 8 + 64, BUF_OUT_A, 256)
                } else {
                    (BUF_IN_B, 8 + 128, BUF_OUT_B, 256)
                };
                write_desc(
                    &mem_m,
                    DESC_ADDR,
                    d_in,
                    in_addr,
                    in_len,
                    VIRTQ_DESC_F_NEXT,
                    d_out,
                );
                write_desc(
                    &mem_m,
                    DESC_ADDR,
                    d_out,
                    out_addr,
                    out_len,
                    VIRTQ_DESC_F_WRITE,
                    0,
                );

                // Race request headers between valid and bogus op/len values using byte writes
                // so the test threads race only same-size accesses on those bytes.
                let (op, declared_len): (u32, u32) = match tick % 4 {
                    0 => (ECHO_OP_COPY, 64),
                    1 => (ECHO_OP_COPY, 128),
                    2 => (0xdead_beef, 0xffff_ffff),
                    _ => (ECHO_OP_COPY, 9999),
                };
                let mut hdr = [0u8; 8];
                hdr[0..4].copy_from_slice(&op.to_le_bytes());
                hdr[4..8].copy_from_slice(&declared_len.to_le_bytes());
                let _ = mem_m.write(GuestAddress(BUF_IN_A), &hdr);
                let _ = mem_m.write(GuestAddress(BUF_IN_B), &hdr);

                tick = tick.wrapping_add(1);
                iters_m.store(tick, Ordering::Release);
            }
        });

        while iters_phase1.load(Ordering::Acquire) == 0 {
            assert!(
                !mutator.is_finished(),
                "phase 1 mutator exited before completing an iteration"
            );
            assert!(
                Instant::now() < deadline,
                "phase 1 mutator startup exceeded deadline"
            );
            std::hint::spin_loop();
        }

        let target_chains = 5_000usize;
        let mut submitted = 0usize;
        while submitted < target_chains {
            assert!(
                Instant::now() < deadline,
                "phase 1 exceeded deadline after {submitted} chains"
            );
            if !t.is_active() {
                // If a torn descriptor caused a validation rejection, reset and re-activate.
                next_driver_avail = 0;
                mem.store_u16(GuestAddress(AVAIL_ADDR + 2), 0, Ordering::Release)
                    .expect("reset avail.idx");
                mem.store_u16(GuestAddress(USED_ADDR + 2), 0, Ordering::Release)
                    .expect("reset used.idx");
                bring_up_device(
                    &mut t,
                    &mem,
                    &irq,
                    VIRTIO_F_VERSION_1,
                    &[QueueLayout {
                        size: Q_SIZE,
                        desc: DESC_ADDR,
                        avail: AVAIL_ADDR,
                        used: USED_ADDR,
                    }],
                );
            }
            let pair = (next_driver_avail % (Q_SIZE / 2)) * 2;
            let slot = u64::from(next_driver_avail & (Q_SIZE - 1));
            mem.store_u16(
                GuestAddress(AVAIL_ADDR + 4 + slot * 2),
                pair,
                Ordering::Relaxed,
            )
            .expect("avail ring");
            next_driver_avail = next_driver_avail.wrapping_add(1);
            mem.store_u16(
                GuestAddress(AVAIL_ADDR + 2),
                next_driver_avail,
                Ordering::Release,
            )
            .expect("avail.idx");
            mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
            submitted += 1;
        }

        drop(stop_guard);
        mutator.join().expect("phase 1 mutator panicked");
    });

    // Phase 2: hostile concurrent mutation injecting out-of-RAM addresses, overflows, zero
    // lengths, INDIRECT flags, cycles, and wild avail.idx values.
    let stop_phase2 = AtomicBool::new(false);
    let iters_phase2 = AtomicU64::new(0);
    let mut resets_observed = 0usize;

    std::thread::scope(|s| {
        let stop_guard = StopOnDrop(&stop_phase2);
        let mem_m = Arc::clone(&mem);
        let stop_m = &stop_phase2;
        let iters_m = &iters_phase2;
        let mutator = s.spawn(move || {
            let mut tick: u64 = 0;
            while !stop_m.load(Ordering::Acquire) {
                match tick % 7 {
                    0 => write_desc(&mem_m, DESC_ADDR, 0, u64::MAX - 4, 16, 0, 0),
                    1 => write_desc(&mem_m, DESC_ADDR, 0, 0xdead_beef_0000, 64, 0, 0),
                    2 => write_desc(&mem_m, DESC_ADDR, 0, BUF_IN_A, 0, 0, 0),
                    3 => write_desc(&mem_m, DESC_ADDR, 0, BUF_IN_A, 72, VIRTQ_DESC_F_INDIRECT, 0),
                    4 => write_desc(&mem_m, DESC_ADDR, 0, BUF_IN_A, 72, VIRTQ_DESC_F_NEXT, 0),
                    5 => {
                        let _ = mem_m.store_u16(
                            GuestAddress(AVAIL_ADDR + 2),
                            (tick as u16).wrapping_add(500),
                            Ordering::Relaxed,
                        );
                    }
                    _ => {
                        write_desc(&mem_m, DESC_ADDR, 0, BUF_IN_A, 8 + 64, VIRTQ_DESC_F_NEXT, 1);
                        write_desc(&mem_m, DESC_ADDR, 1, BUF_OUT_A, 256, VIRTQ_DESC_F_WRITE, 0);
                    }
                }
                tick = tick.wrapping_add(1);
                iters_m.store(tick, Ordering::Release);
            }
        });

        while iters_phase2.load(Ordering::Acquire) == 0 {
            assert!(
                !mutator.is_finished(),
                "phase 2 mutator exited before completing an iteration"
            );
            assert!(
                Instant::now() < deadline,
                "phase 2 mutator startup exceeded deadline"
            );
            std::hint::spin_loop();
        }

        for _ in 0..2_000 {
            assert!(Instant::now() < deadline, "phase 2 exceeded deadline");
            if !t.is_active() {
                resets_observed += 1;
                mem.store_u16(GuestAddress(AVAIL_ADDR + 2), 0, Ordering::Release)
                    .expect("reset avail.idx");
                bring_up_device(
                    &mut t,
                    &mem,
                    &irq,
                    VIRTIO_F_VERSION_1,
                    &[QueueLayout {
                        size: Q_SIZE,
                        desc: DESC_ADDR,
                        avail: AVAIL_ADDR,
                        used: USED_ADDR,
                    }],
                );
            }
            let _ = mem.store_u16(GuestAddress(AVAIL_ADDR + 4), 0, Ordering::Relaxed);
            let cur = mem
                .load_u16(GuestAddress(AVAIL_ADDR + 2), Ordering::Relaxed)
                .expect("load avail.idx");
            let _ = mem.store_u16(
                GuestAddress(AVAIL_ADDR + 2),
                cur.wrapping_add(1),
                Ordering::Release,
            );
            mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
        }

        drop(stop_guard);
        mutator.join().expect("phase 2 mutator panicked");
    });

    // Phase 3: flip descriptor 0's `len` field alone between two valid values and a value above
    // the device's `max_readable` limit so a double read of `len` is caught.
    write_desc(&mem, DESC_ADDR, 0, BUF_IN_A, 8 + 64, VIRTQ_DESC_F_NEXT, 1);
    write_desc(&mem, DESC_ADDR, 1, BUF_OUT_A, 256, VIRTQ_DESC_F_WRITE, 0);
    mem.store_u16(GuestAddress(AVAIL_ADDR + 2), 0, Ordering::Release)
        .expect("reset avail.idx");
    mem.store_u16(GuestAddress(USED_ADDR + 2), 0, Ordering::Release)
        .expect("reset used.idx");
    bring_up_device(
        &mut t,
        &mem,
        &irq,
        VIRTIO_F_VERSION_1,
        &[QueueLayout {
            size: Q_SIZE,
            desc: DESC_ADDR,
            avail: AVAIL_ADDR,
            used: USED_ADDR,
        }],
    );

    let stop_phase3 = AtomicBool::new(false);
    let iters_phase3 = AtomicU64::new(0);
    let mut next_avail_phase3: u16 = 0;

    std::thread::scope(|s| {
        let stop_guard = StopOnDrop(&stop_phase3);
        let mem_m = Arc::clone(&mem);
        let stop_m = &stop_phase3;
        let iters_m = &iters_phase3;
        let mutator = s.spawn(move || {
            const LENS: [u32; 3] = [8 + 64, 8 + 128, 1024];
            let mut tick: u64 = 0;
            while !stop_m.load(Ordering::Acquire) {
                let len = LENS[(tick % 3) as usize];
                let _ = mem_m.write(GuestAddress(DESC_ADDR + 8), &len.to_le_bytes());
                tick = tick.wrapping_add(1);
                iters_m.store(tick, Ordering::Release);
            }
        });

        while iters_phase3.load(Ordering::Acquire) == 0 {
            assert!(
                !mutator.is_finished(),
                "phase 3 mutator exited before completing an iteration"
            );
            assert!(
                Instant::now() < deadline,
                "phase 3 mutator startup exceeded deadline"
            );
            std::hint::spin_loop();
        }

        for _ in 0..5_000 {
            assert!(Instant::now() < deadline, "phase 3 exceeded deadline");
            if !t.is_active() {
                next_avail_phase3 = 0;
                mem.store_u16(GuestAddress(AVAIL_ADDR + 2), 0, Ordering::Release)
                    .expect("reset avail.idx");
                mem.store_u16(GuestAddress(USED_ADDR + 2), 0, Ordering::Release)
                    .expect("reset used.idx");
                bring_up_device(
                    &mut t,
                    &mem,
                    &irq,
                    VIRTIO_F_VERSION_1,
                    &[QueueLayout {
                        size: Q_SIZE,
                        desc: DESC_ADDR,
                        avail: AVAIL_ADDR,
                        used: USED_ADDR,
                    }],
                );
            }
            let slot = u64::from(next_avail_phase3 & (Q_SIZE - 1));
            mem.store_u16(
                GuestAddress(AVAIL_ADDR + 4 + slot * 2),
                0,
                Ordering::Relaxed,
            )
            .expect("avail ring");
            next_avail_phase3 = next_avail_phase3.wrapping_add(1);
            mem.store_u16(
                GuestAddress(AVAIL_ADDR + 2),
                next_avail_phase3,
                Ordering::Release,
            )
            .expect("avail.idx");
            mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
        }

        drop(stop_guard);
        mutator.join().expect("phase 3 mutator panicked");
    });

    let st = stats.lock().expect("stats");
    assert!(
        st.completed_requests + st.rejected_headers >= 2_000,
        "expected thousands of processed requests, got {} completed + {} rejected",
        st.completed_requests,
        st.rejected_headers
    );
    assert!(
        resets_observed > 0,
        "expected hostile phase 2 mutations to trigger DEVICE_NEEDS_RESET at least once"
    );
}

/// Register accesses of the wrong width or to unassigned offsets, a queue selected past the last,
/// a queue size that is zero, too large or not a power of two, ring addresses that are unaligned
/// or outside guest RAM, `DRIVER_OK` before `FEATURES_OK`, and writes after the device has failed
/// are each ignored or put the device in its failed state. None panics, and none enables a queue.
#[test]
fn out_of_order_and_malformed_transport_writes_fail_closed() {
    let mem = make_guest_memory(RAM_SIZE);
    let irq = TestIrq::new();
    let (dev, stats) = EchoDevice::new(ECHO_FEAT_LOW, vec![16], 4096, 4096);
    let mut t = MmioTransport::new(Box::new(dev)).expect("MmioTransport::new");

    // 1. Wrong-width reads below 0x100 return zeros; wrong-width writes are ignored.
    for width in [0usize, 1, 2, 3, 5, 8] {
        let mut buf = vec![0xaau8; width];
        t.read(REG_MAGIC_VALUE, &mut buf);
        assert!(buf.iter().all(|&b| b == 0));

        let write_data = vec![0x01u8; width];
        t.write(REG_STATUS, &write_data, &mem, &irq);
        assert_eq!(mmio_read_u32(&mut t, REG_STATUS), 0);
    }

    // 2. Unassigned offsets (including legacy v1 offsets 0x028, 0x03c, 0x040) and write-only
    // registers return zeros on read and ignore writes.
    for off in [
        0x018u64,
        0x028,
        0x03c,
        0x040,
        0x048,
        0x054,
        0x074,
        0x0b0,
        0x0f8,
        0x0fd,
        0x0ff,
        REG_QUEUE_SEL,
        REG_QUEUE_NUM,
        REG_DRIVER_FEATURES,
        REG_QUEUE_NOTIFY,
    ] {
        let mut buf = [0xeeu8; 4];
        t.read(off, &mut buf);
        assert_eq!(buf, [0u8; 4], "expected zero read at offset {off:#x}");
        t.write(off, &0xffff_ffffu32.to_le_bytes(), &mem, &irq);
    }
    // Writes to read-only registers are ignored.
    for ro in [
        REG_MAGIC_VALUE,
        REG_VERSION,
        REG_DEVICE_ID,
        REG_VENDOR_ID,
        REG_DEVICE_FEATURES,
        REG_QUEUE_NUM_MAX,
        REG_INTERRUPT_STATUS,
        REG_CONFIG_GENERATION,
    ] {
        mmio_write_u32(&mut t, ro, 0x1234_5678, &mem, &irq);
    }
    assert_eq!(mmio_read_u32(&mut t, REG_MAGIC_VALUE), VIRTIO_MMIO_MAGIC);
    assert_eq!(mmio_read_u32(&mut t, REG_VERSION), VIRTIO_MMIO_VERSION);
    assert_eq!(mmio_read_u32(&mut t, REG_STATUS), 0);

    // 3. Out-of-order status transitions put device in FAILED and never activate.
    // 3a. DRIVER before ACKNOWLEDGE.
    mmio_write_u32(&mut t, REG_STATUS, STATUS_DRIVER, &mem, &irq);
    assert_ne!(mmio_read_u32(&mut t, REG_STATUS) & STATUS_FAILED, 0);
    assert!(!t.is_active());

    // 3b. DRIVER_OK directly from 0.
    mmio_write_u32(&mut t, REG_STATUS, 0, &mem, &irq);
    mmio_write_u32(&mut t, REG_STATUS, STATUS_DRIVER_OK, &mem, &irq);
    assert_ne!(mmio_read_u32(&mut t, REG_STATUS) & STATUS_FAILED, 0);

    // 3c. DRIVER_OK after ACK|DRIVER (before FEATURES_OK).
    mmio_write_u32(&mut t, REG_STATUS, 0, &mem, &irq);
    mmio_write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE, &mem, &irq);
    mmio_write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER,
        &mem,
        &irq,
    );
    mmio_write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_DRIVER_OK,
        &mem,
        &irq,
    );
    assert_ne!(mmio_read_u32(&mut t, REG_STATUS) & STATUS_FAILED, 0);
    assert_eq!(stats.lock().expect("stats").activate_count, 0);

    // 3d. Unknown status bits or clearing an already-set bit.
    mmio_write_u32(&mut t, REG_STATUS, 0, &mem, &irq);
    mmio_write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE, &mem, &irq);
    mmio_write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE | 0x10, &mem, &irq);
    assert_ne!(mmio_read_u32(&mut t, REG_STATUS) & STATUS_FAILED, 0);

    mmio_write_u32(&mut t, REG_STATUS, 0, &mem, &irq);
    mmio_write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE, &mem, &irq);
    mmio_write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER,
        &mem,
        &irq,
    );
    mmio_write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE, &mem, &irq); // cleared DRIVER
    assert_ne!(mmio_read_u32(&mut t, REG_STATUS) & STATUS_FAILED, 0);

    // 4. Feature negotiation refusals (FEATURES_OK stays clear).
    mmio_write_u32(&mut t, REG_STATUS, 0, &mem, &irq);
    mmio_write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE, &mem, &irq);
    mmio_write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER,
        &mem,
        &irq,
    );

    // Missing VIRTIO_F_VERSION_1.
    mmio_write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 0, &mem, &irq);
    mmio_write_u32(
        &mut t,
        REG_DRIVER_FEATURES,
        ECHO_FEAT_LOW as u32,
        &mem,
        &irq,
    );
    mmio_write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        &mem,
        &irq,
    );
    assert_eq!(
        mmio_read_u32(&mut t, REG_STATUS),
        STATUS_ACKNOWLEDGE | STATUS_DRIVER
    );

    // Unoffered feature bit in low word.
    mmio_write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 0, &mem, &irq);
    mmio_write_u32(&mut t, REG_DRIVER_FEATURES, 1 << 7, &mem, &irq);
    mmio_write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 1, &mem, &irq);
    mmio_write_u32(&mut t, REG_DRIVER_FEATURES, 1, &mem, &irq);
    mmio_write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        &mem,
        &irq,
    );
    assert_eq!(
        mmio_read_u32(&mut t, REG_STATUS),
        STATUS_ACKNOWLEDGE | STATUS_DRIVER
    );

    // Unoffered feature bit >= 64 (word 2).
    mmio_write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 0, &mem, &irq);
    mmio_write_u32(&mut t, REG_DRIVER_FEATURES, 0, &mem, &irq);
    mmio_write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 2, &mem, &irq);
    mmio_write_u32(&mut t, REG_DRIVER_FEATURES, 1, &mem, &irq);
    mmio_write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        &mem,
        &irq,
    );
    assert_eq!(
        mmio_read_u32(&mut t, REG_STATUS),
        STATUS_ACKNOWLEDGE | STATUS_DRIVER
    );

    // Attempting to enable a queue BEFORE FEATURES_OK fails closed.
    configure_queue(
        &mut t,
        &mem,
        &irq,
        0,
        &QueueLayout {
            size: 16,
            desc: RAM_BASE + 0x1000,
            avail: RAM_BASE + 0x2000,
            used: RAM_BASE + 0x3000,
        },
    );
    assert_eq!(mmio_read_u32(&mut t, REG_QUEUE_READY), 0);

    // Clean reset and valid feature negotiation up to FEATURES_OK.
    mmio_write_u32(&mut t, REG_STATUS, 0, &mem, &irq);
    mmio_write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE, &mem, &irq);
    mmio_write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER,
        &mem,
        &irq,
    );
    mmio_write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 0, &mem, &irq);
    mmio_write_u32(
        &mut t,
        REG_DRIVER_FEATURES,
        ECHO_FEAT_LOW as u32,
        &mem,
        &irq,
    );
    mmio_write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 1, &mem, &irq);
    mmio_write_u32(&mut t, REG_DRIVER_FEATURES, 1, &mem, &irq);
    mmio_write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        &mem,
        &irq,
    );
    assert_eq!(
        mmio_read_u32(&mut t, REG_STATUS),
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK
    );

    // Changing features after FEATURES_OK is ignored.
    mmio_write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 0, &mem, &irq);
    mmio_write_u32(&mut t, REG_DRIVER_FEATURES, 0, &mem, &irq);
    assert_eq!(t.negotiated_features(), ECHO_FEAT_LOW | VIRTIO_F_VERSION_1);

    // 5. Queue selected past the last.
    for bad_sel in [1u32, 2, u32::MAX] {
        mmio_write_u32(&mut t, REG_QUEUE_SEL, bad_sel, &mem, &irq);
        assert_eq!(mmio_read_u32(&mut t, REG_QUEUE_NUM_MAX), 0);
        assert_eq!(mmio_read_u32(&mut t, REG_QUEUE_READY), 0);
        mmio_write_u32(&mut t, REG_QUEUE_NUM, 16, &mem, &irq);
        mmio_write_u32(&mut t, REG_QUEUE_READY, 1, &mem, &irq);
        assert_eq!(mmio_read_u32(&mut t, REG_QUEUE_READY), 0);
    }

    // 6. Invalid queue sizes (zero, not power of two, > max_size, > u16::MAX).
    let good_desc = RAM_BASE + 0x1000;
    let good_avail = RAM_BASE + 0x2000;
    let good_used = RAM_BASE + 0x3000;
    for bad_size in [0u32, 3, 6, 32, 65_536, 65_536 + 16, u32::MAX] {
        mmio_write_u32(&mut t, REG_QUEUE_SEL, 0, &mem, &irq);
        mmio_write_u32(&mut t, REG_QUEUE_NUM, bad_size, &mem, &irq);
        mmio_write_u32(&mut t, REG_QUEUE_DESC_LOW, good_desc as u32, &mem, &irq);
        mmio_write_u32(
            &mut t,
            REG_QUEUE_DESC_HIGH,
            (good_desc >> 32) as u32,
            &mem,
            &irq,
        );
        mmio_write_u32(&mut t, REG_QUEUE_DRIVER_LOW, good_avail as u32, &mem, &irq);
        mmio_write_u32(
            &mut t,
            REG_QUEUE_DRIVER_HIGH,
            (good_avail >> 32) as u32,
            &mem,
            &irq,
        );
        mmio_write_u32(&mut t, REG_QUEUE_DEVICE_LOW, good_used as u32, &mem, &irq);
        mmio_write_u32(
            &mut t,
            REG_QUEUE_DEVICE_HIGH,
            (good_used >> 32) as u32,
            &mem,
            &irq,
        );
        mmio_write_u32(&mut t, REG_QUEUE_READY, 1, &mem, &irq);
        assert_eq!(
            mmio_read_u32(&mut t, REG_QUEUE_READY),
            0,
            "bad queue size {bad_size} must not become ready"
        );
    }

    // 7. Unaligned or out-of-RAM ring addresses.
    let bad_layouts = [
        QueueLayout {
            size: 16,
            desc: good_desc + 8, // unaligned desc
            avail: good_avail,
            used: good_used,
        },
        QueueLayout {
            size: 16,
            desc: good_desc,
            avail: good_avail + 1, // unaligned avail
            used: good_used,
        },
        QueueLayout {
            size: 16,
            desc: good_desc,
            avail: good_avail,
            used: good_used + 2, // unaligned used
        },
        QueueLayout {
            size: 16,
            desc: 0x0, // outside RAM
            avail: good_avail,
            used: good_used,
        },
        QueueLayout {
            size: 16,
            desc: good_desc,
            avail: RAM_BASE + RAM_SIZE as u64 - 8, // straddles end of RAM
            used: good_used,
        },
        QueueLayout {
            size: 16,
            desc: good_desc,
            avail: good_avail,
            used: u64::MAX - 15, // overflows u64
        },
        QueueLayout {
            size: 16,
            desc: good_desc,
            avail: good_desc + 16, // overlaps desc
            used: good_used,
        },
    ];
    for layout in &bad_layouts {
        configure_queue(&mut t, &mem, &irq, 0, layout);
        assert_eq!(mmio_read_u32(&mut t, REG_QUEUE_READY), 0);
    }

    // 8. DRIVER_OK with no ready queue puts the device into FAILED.
    mmio_write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        &mem,
        &irq,
    );
    assert_ne!(mmio_read_u32(&mut t, REG_STATUS) & STATUS_FAILED, 0);
    assert!(!t.is_active());
    assert_eq!(stats.lock().expect("stats").activate_count, 0);

    // 9. Writes after FAILED are ignored and cannot enable a queue, notify, or write config.
    configure_queue(
        &mut t,
        &mem,
        &irq,
        0,
        &QueueLayout {
            size: 16,
            desc: good_desc,
            avail: good_avail,
            used: good_used,
        },
    );
    assert_eq!(mmio_read_u32(&mut t, REG_QUEUE_READY), 0);
    mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
    t.write(REG_CONFIG, &[0x99], &mem, &irq);
    assert_eq!(stats.lock().expect("stats").notify_count, 0);
    assert_eq!(stats.lock().expect("stats").config[0], 0);

    // 10. Reconfiguring a ready queue is ignored.
    mmio_write_u32(&mut t, REG_STATUS, 0, &mem, &irq);
    mmio_write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE, &mem, &irq);
    mmio_write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER,
        &mem,
        &irq,
    );
    mmio_write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 1, &mem, &irq);
    mmio_write_u32(&mut t, REG_DRIVER_FEATURES, 1, &mem, &irq);
    mmio_write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        &mem,
        &irq,
    );
    configure_queue(
        &mut t,
        &mem,
        &irq,
        0,
        &QueueLayout {
            size: 16,
            desc: good_desc,
            avail: good_avail,
            used: good_used,
        },
    );
    assert_eq!(mmio_read_u32(&mut t, REG_QUEUE_READY), 1);
    mmio_write_u32(&mut t, REG_QUEUE_NUM, 8, &mem, &irq);
    mmio_write_u32(&mut t, REG_QUEUE_DESC_LOW, 0, &mem, &irq);
    mmio_write_u32(&mut t, REG_QUEUE_READY, 2, &mem, &irq); // invalid QueueReady value
    assert_eq!(t.queues()[0].size(), 16);
    assert_eq!(t.queues()[0].desc_table(), GuestAddress(good_desc));
    assert_eq!(mmio_read_u32(&mut t, REG_QUEUE_READY), 1);

    // Device activate() failure puts the transport into FAILED.
    stats.lock().expect("stats").fail_activate = true;
    mmio_write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        &mem,
        &irq,
    );
    assert_ne!(mmio_read_u32(&mut t, REG_STATUS) & STATUS_FAILED, 0);
    assert!(!t.is_active());
    stats.lock().expect("stats").fail_activate = false;

    // Out-of-range QueueNotify after a clean activation is ignored.
    bring_up_device(
        &mut t,
        &mem,
        &irq,
        VIRTIO_F_VERSION_1,
        &[QueueLayout {
            size: 16,
            desc: good_desc,
            avail: good_avail,
            used: good_used,
        }],
    );
    assert!(t.is_active());
    mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 1, &mem, &irq);
    mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, u32::MAX, &mem, &irq);
    assert_eq!(stats.lock().expect("stats").notify_count, 0);

    // On an active device, QueueReady = 0 is ignored: the queue stays ready and serves requests.
    mmio_write_u32(&mut t, REG_QUEUE_SEL, 0, &mem, &irq);
    mmio_write_u32(&mut t, REG_QUEUE_READY, 0, &mem, &irq);
    assert_eq!(mmio_read_u32(&mut t, REG_QUEUE_READY), 1);
    assert!(t.queues()[0].is_ready());
    assert_eq!(t.queues()[0].size(), 16);
    assert!(t.is_active());

    let req_addr = RAM_BASE + 0x1_0000;
    let resp_addr = RAM_BASE + 0x1_0100;
    let payload = b"still active";
    let mut frame = Vec::with_capacity(8 + payload.len());
    frame.extend_from_slice(&ECHO_OP_COPY.to_le_bytes());
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(payload);
    mem.write(GuestAddress(req_addr), &frame).expect("frame");
    write_desc(
        &mem,
        good_desc,
        0,
        req_addr,
        frame.len() as u32,
        VIRTQ_DESC_F_NEXT,
        1,
    );
    write_desc(&mem, good_desc, 1, resp_addr, 64, VIRTQ_DESC_F_WRITE, 0);
    mem.store_u16(GuestAddress(good_avail + 4), 0, Ordering::Relaxed)
        .expect("avail ring[0]");
    mem.store_u16(GuestAddress(good_avail + 2), 1, Ordering::Release)
        .expect("avail.idx = 1");
    mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);

    assert_eq!(
        mem.load_u16(GuestAddress(good_used + 2), Ordering::Acquire),
        Ok(1)
    );
    let mut echoed = vec![0u8; payload.len()];
    mem.read(GuestAddress(resp_addr), &mut echoed)
        .expect("read response");
    assert_eq!(echoed.as_slice(), payload);
    assert_eq!(stats.lock().expect("stats").completed_requests, 1);
    assert_eq!(mmio_read_u32(&mut t, REG_INTERRUPT_STATUS), INTERRUPT_VRING);

    // InterruptACK is also honoured in FAILED state.
    mmio_write_u32(&mut t, REG_STATUS, STATUS_FAILED, &mem, &irq);
    assert_ne!(mmio_read_u32(&mut t, REG_STATUS) & STATUS_FAILED, 0);
    mmio_write_u32(&mut t, REG_INTERRUPT_ACK, INTERRUPT_VRING, &mem, &irq);
    assert_eq!(mmio_read_u32(&mut t, REG_INTERRUPT_STATUS), 0);
    assert_ne!(mmio_read_u32(&mut t, REG_STATUS) & STATUS_FAILED, 0);
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        loop {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("rvisor-vivid-{tag}-{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self { path },
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => panic!("create temp dir: {err}"),
            }
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct DriverQueue {
    layout: QueueLayout,
    next_avail: u16,
    last_used: u16,
}

impl DriverQueue {
    fn new(layout: QueueLayout) -> Self {
        Self {
            layout,
            next_avail: 0,
            last_used: 0,
        }
    }

    fn reset(&mut self, mem: &GuestMemory) {
        let avail_len = 6 + usize::from(self.layout.size) * 2;
        let used_len = 6 + usize::from(self.layout.size) * 8;
        mem.write(GuestAddress(self.layout.avail), &vec![0u8; avail_len])
            .expect("zero avail");
        mem.write(GuestAddress(self.layout.used), &vec![0u8; used_len])
            .expect("zero used");
        self.next_avail = 0;
        self.last_used = 0;
    }

    fn submit_chain(&mut self, mem: &GuestMemory, head: u16, segs: &[(u64, u32, bool)]) {
        assert!(!segs.is_empty());
        for (i, &(addr, len, writable)) in segs.iter().enumerate() {
            let desc_idx = head + i as u16;
            let mut flags = if writable { VIRTQ_DESC_F_WRITE } else { 0 };
            let next = if i + 1 < segs.len() {
                flags |= VIRTQ_DESC_F_NEXT;
                desc_idx + 1
            } else {
                0
            };
            write_desc(mem, self.layout.desc, desc_idx, addr, len, flags, next);
        }
        let slot = u64::from(self.next_avail & (self.layout.size - 1));
        mem.store_u16(
            GuestAddress(self.layout.avail + 4 + slot * 2),
            head,
            Ordering::Relaxed,
        )
        .expect("avail ring");
        self.next_avail = self.next_avail.wrapping_add(1);
        mem.store_u16(
            GuestAddress(self.layout.avail + 2),
            self.next_avail,
            Ordering::Release,
        )
        .expect("avail idx");
    }

    fn used_idx(&self, mem: &GuestMemory) -> u16 {
        mem.load_u16(GuestAddress(self.layout.used + 2), Ordering::Acquire)
            .expect("used idx")
    }

    fn pop_used(&mut self, mem: &GuestMemory) -> Option<(u16, u32)> {
        let idx = self.used_idx(mem);
        if self.last_used == idx {
            return None;
        }
        let slot = u64::from(self.last_used & (self.layout.size - 1));
        let elem = self.layout.used + 4 + slot * 8;
        let id = mem
            .load_u32(GuestAddress(elem), Ordering::Relaxed)
            .expect("used id") as u16;
        let len = mem
            .load_u32(GuestAddress(elem + 4), Ordering::Relaxed)
            .expect("used len");
        self.last_used = self.last_used.wrapping_add(1);
        Some((id, len))
    }
}

fn encode_blk_hdr(req_type: u32, sector: u64) -> [u8; 16] {
    let mut hdr = [0u8; 16];
    hdr[0..4].copy_from_slice(&req_type.to_le_bytes());
    hdr[8..16].copy_from_slice(&sector.to_le_bytes());
    hdr
}

/// A guest that floods console output faster than the host reads it, or submits the largest
/// descriptor chains the queue allows, does not grow the monitor's memory past a bound fixed when
/// the device was configured.
#[test]
fn guest_cannot_grow_monitor_memory_without_bound() {
    // 16 MiB guest RAM to hold chains up to and past the 1 MiB console and 8 MiB block limits.
    let mem = make_guest_memory(16 * 1024 * 1024);
    let irq = TestIrq::new();

    // Part 1: Flood console output while the host never reads.
    const OUT_CAP: usize = 256;
    const IN_CAP: usize = 128;
    let (console, handle) =
        Console::new(OUT_CAP, IN_CAP, console::DEFAULT_INPUT_QUEUE_SIZE).expect("Console::new");
    let mut ct = MmioTransport::new(Box::new(console)).expect("MmioTransport::new");
    let mut rx_q = DriverQueue::new(QueueLayout {
        size: 16,
        desc: RAM_BASE + 0x1000,
        avail: RAM_BASE + 0x2000,
        used: RAM_BASE + 0x3000,
    });
    let mut tx_q = DriverQueue::new(QueueLayout {
        size: 16,
        desc: RAM_BASE + 0x4000,
        avail: RAM_BASE + 0x5000,
        used: RAM_BASE + 0x6000,
    });
    rx_q.reset(&mem);
    tx_q.reset(&mem);
    bring_up_device(
        &mut ct,
        &mem,
        &irq,
        VIRTIO_F_VERSION_1,
        &[
            QueueLayout {
                size: rx_q.layout.size,
                desc: rx_q.layout.desc,
                avail: rx_q.layout.avail,
                used: rx_q.layout.used,
            },
            QueueLayout {
                size: tx_q.layout.size,
                desc: tx_q.layout.desc,
                avail: tx_q.layout.avail,
                used: tx_q.layout.used,
            },
        ],
    );

    // Submit 10 chains of 100 bytes each (1,000 bytes > 256-byte output ring).
    let mut expected_tx = Vec::new();
    for i in 0u16..10 {
        let addr = RAM_BASE + 0x1_0000 + u64::from(i) * 256;
        let payload: Vec<u8> = (0u8..100)
            .map(|b| b.wrapping_add((i as u8).wrapping_mul(17)))
            .collect();
        expected_tx.extend_from_slice(&payload);
        mem.write(GuestAddress(addr), &payload).expect("tx buf");
        tx_q.submit_chain(&mem, i, &[(addr, 100, false)]);
    }
    mmio_write_u32(&mut ct, REG_QUEUE_NOTIFY, TX_QUEUE as u32, &mem, &irq);

    // Exactly 2 chains (200 bytes) fit completely; chain 2 stalls at 56/100 bytes (ring full at
    // 256 bytes); chains 3..10 remain unpopped in the available ring.
    assert_eq!(handle.output_capacity(), OUT_CAP);
    assert_eq!(handle.output_len(), OUT_CAP);
    assert_eq!(tx_q.used_idx(&mem), 2);

    // Notifying again while the host still has not read consumes nothing further.
    mmio_write_u32(&mut ct, REG_QUEUE_NOTIFY, TX_QUEUE as u32, &mem, &irq);
    assert_eq!(handle.output_len(), OUT_CAP);
    assert_eq!(tx_q.used_idx(&mem), 2);

    // Input ring also refuses bytes beyond input_capacity.
    assert_eq!(handle.input_capacity(), IN_CAP);
    assert_eq!(handle.write_input(&[0x5au8; 300]), IN_CAP);
    assert_eq!(handle.input_len(), IN_CAP);
    assert_eq!(handle.write_input(b"extra"), 0);

    // Now drain output in odd-sized chunks, delivering host_event after each read.
    let mut received_tx = Vec::new();
    let mut chunk = [0u8; 37];
    for _ in 0..200 {
        let n = handle.read_output(&mut chunk);
        received_tx.extend_from_slice(&chunk[..n]);
        assert!(handle.output_len() <= OUT_CAP);
        ct.host_event(&mem, &irq);
        assert!(handle.output_len() <= OUT_CAP);
        if tx_q.used_idx(&mem) == 10 && handle.output_len() == 0 {
            break;
        }
    }
    assert_eq!(tx_q.used_idx(&mem), 10);
    for expected_head in 0u16..10 {
        assert_eq!(tx_q.pop_used(&mem), Some((expected_head, 0)));
    }
    assert_eq!(received_tx, expected_tx);

    // Part 2: Largest chains allowed by the console (MAX_CHAIN_BYTES = 1 MiB) and SCRATCH_SIZE.
    let (console_big, handle_big) = Console::new(
        console::SCRATCH_SIZE,
        console::SCRATCH_SIZE * 2,
        console::DEFAULT_INPUT_QUEUE_SIZE,
    )
    .expect("Console::new");
    let mut ct_big = MmioTransport::new(Box::new(console_big)).expect("MmioTransport::new");
    rx_q.reset(&mem);
    tx_q.reset(&mem);
    bring_up_device(
        &mut ct_big,
        &mem,
        &irq,
        VIRTIO_F_VERSION_1,
        &[
            QueueLayout {
                size: rx_q.layout.size,
                desc: rx_q.layout.desc,
                avail: rx_q.layout.avail,
                used: rx_q.layout.used,
            },
            QueueLayout {
                size: tx_q.layout.size,
                desc: tx_q.layout.desc,
                avail: tx_q.layout.avail,
                used: tx_q.layout.used,
            },
        ],
    );

    let big_addr = RAM_BASE + 0x10_0000;
    let quarter = (console::MAX_CHAIN_BYTES / 4) as u32;
    assert_eq!(u64::from(quarter) * 4, console::MAX_CHAIN_BYTES);
    // Stamp distinct markers at the start and end of the 1 MiB chain.
    mem.write(GuestAddress(big_addr), b"START1M")
        .expect("start");
    mem.write(
        GuestAddress(big_addr + console::MAX_CHAIN_BYTES - 5),
        b"END1M",
    )
    .expect("end");

    tx_q.submit_chain(
        &mem,
        0,
        &[
            (big_addr, quarter, false),
            (big_addr + u64::from(quarter), quarter, false),
            (big_addr + u64::from(quarter) * 2, quarter, false),
            (big_addr + u64::from(quarter) * 3, quarter, false),
        ],
    );
    mmio_write_u32(&mut ct_big, REG_QUEUE_NOTIFY, TX_QUEUE as u32, &mem, &irq);
    assert_eq!(handle_big.output_len(), console::SCRATCH_SIZE);
    assert_eq!(tx_q.used_idx(&mem), 0);

    let mut drained_total: u64 = 0;
    let mut first_bytes = Vec::new();
    let mut last_bytes = Vec::new();
    let mut read_buf = vec![0u8; console::SCRATCH_SIZE];
    while tx_q.used_idx(&mem) < 1 || handle_big.output_len() > 0 {
        let n = handle_big.read_output(&mut read_buf);
        if n > 0 {
            if first_bytes.len() < 7 {
                let take = (7 - first_bytes.len()).min(n);
                first_bytes.extend_from_slice(&read_buf[..take]);
            }
            if n >= 5 {
                last_bytes.clear();
                last_bytes.extend_from_slice(&read_buf[n - 5..n]);
            } else {
                last_bytes.extend_from_slice(&read_buf[..n]);
                if last_bytes.len() > 5 {
                    let drop = last_bytes.len() - 5;
                    last_bytes.drain(..drop);
                }
            }
            drained_total += n as u64;
        }
        assert!(handle_big.output_len() <= console::SCRATCH_SIZE);
        ct_big.host_event(&mem, &irq);
    }
    assert_eq!(drained_total, console::MAX_CHAIN_BYTES);
    assert_eq!(first_bytes.as_slice(), b"START1M");
    assert_eq!(last_bytes.as_slice(), b"END1M");
    assert_eq!(tx_q.pop_used(&mem), Some((0, 0)));

    // RX transfer larger than console::SCRATCH_SIZE delivers all bytes across scratch chunks.
    let rx_over_scratch_len = console::SCRATCH_SIZE + 137;
    let rx_over_scratch: Vec<u8> = (0..rx_over_scratch_len)
        .map(|i| (i.wrapping_mul(29) & 0xff) as u8)
        .collect();
    assert_eq!(
        handle_big.write_input(&rx_over_scratch),
        rx_over_scratch_len
    );
    rx_q.submit_chain(&mem, 0, &[(big_addr, rx_over_scratch_len as u32, true)]);
    mmio_write_u32(&mut ct_big, REG_QUEUE_NOTIFY, RX_QUEUE as u32, &mem, &irq);
    assert_eq!(rx_q.pop_used(&mem), Some((0, rx_over_scratch_len as u32)));
    let mut rx_got = vec![0u8; rx_over_scratch_len];
    mem.read(GuestAddress(big_addr), &mut rx_got)
        .expect("read rx over scratch");
    assert_eq!(rx_got, rx_over_scratch);

    // One byte over console::MAX_CHAIN_BYTES on TX is refused with DEVICE_NEEDS_RESET.
    tx_q.submit_chain(
        &mem,
        0,
        &[
            (big_addr, quarter, false),
            (big_addr + u64::from(quarter), quarter, false),
            (big_addr + u64::from(quarter) * 2, quarter, false),
            (big_addr + u64::from(quarter) * 3, quarter, false),
            (big_addr + console::MAX_CHAIN_BYTES, 1, false),
        ],
    );
    let cfg_before = irq.config_count();
    mmio_write_u32(&mut ct_big, REG_QUEUE_NOTIFY, TX_QUEUE as u32, &mem, &irq);
    assert!(!ct_big.is_active());
    assert_ne!(ct_big.status() & STATUS_DEVICE_NEEDS_RESET, 0);
    assert_eq!(irq.config_count(), cfg_before + 1);
    assert_eq!(tx_q.used_idx(&mem), 1);

    // Reset console and confirm RX chain over console::MAX_CHAIN_BYTES is also refused.
    rx_q.reset(&mem);
    tx_q.reset(&mem);
    bring_up_device(
        &mut ct_big,
        &mem,
        &irq,
        VIRTIO_F_VERSION_1,
        &[
            QueueLayout {
                size: rx_q.layout.size,
                desc: rx_q.layout.desc,
                avail: rx_q.layout.avail,
                used: rx_q.layout.used,
            },
            QueueLayout {
                size: tx_q.layout.size,
                desc: tx_q.layout.desc,
                avail: tx_q.layout.avail,
                used: tx_q.layout.used,
            },
        ],
    );
    assert_eq!(handle_big.write_input(b"!"), 1);
    rx_q.submit_chain(
        &mem,
        0,
        &[
            (big_addr, quarter, true),
            (big_addr + u64::from(quarter), quarter, true),
            (big_addr + u64::from(quarter) * 2, quarter, true),
            (big_addr + u64::from(quarter) * 3, quarter, true),
            (big_addr + console::MAX_CHAIN_BYTES, 1, true),
        ],
    );
    mmio_write_u32(&mut ct_big, REG_QUEUE_NOTIFY, RX_QUEUE as u32, &mem, &irq);
    assert!(!ct_big.is_active());
    assert_ne!(ct_big.status() & STATUS_DEVICE_NEEDS_RESET, 0);
    assert_eq!(rx_q.used_idx(&mem), 0);

    // Part 3: Largest chains allowed by the block device (MAX_DATA_BYTES = 8 MiB).
    let tmp = TempDir::new("blk-bound");
    let disk_path = tmp.path().join("disk.img");
    {
        let f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&disk_path)
            .expect("create 8 MiB disk");
        f.set_len(block::MAX_DATA_BYTES).expect("set_len 8 MiB");
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&disk_path)
        .expect("open 8 MiB disk");
    let backend = FileBlockBackend::new(file).expect("FileBlockBackend::new");
    let blk = Block::new(backend, false, 16).expect("Block::new");
    let mut bt = MmioTransport::new(Box::new(blk)).expect("MmioTransport::new");
    let mut bq = DriverQueue::new(QueueLayout {
        size: 16,
        desc: RAM_BASE + 0x1000,
        avail: RAM_BASE + 0x2000,
        used: RAM_BASE + 0x3000,
    });
    let blk_features = VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_SEG_MAX | VIRTIO_BLK_F_FLUSH;
    bq.reset(&mem);
    bring_up_device(
        &mut bt,
        &mem,
        &irq,
        blk_features,
        &[QueueLayout {
            size: bq.layout.size,
            desc: bq.layout.desc,
            avail: bq.layout.avail,
            used: bq.layout.used,
        }],
    );

    let hdr_addr = RAM_BASE + 0x8000;
    let status_addr = RAM_BASE + 0x8100;
    let data_addr = RAM_BASE + 0x10_0000;
    let max_data = block::MAX_DATA_BYTES as u32;

    // Exact 8 MiB write (total readable = MAX_READABLE_BYTES) succeeds, including across SCRATCH_SIZE.
    let scratch_boundary = block::SCRATCH_SIZE as u64;
    mem.write(GuestAddress(data_addr), b"BLK8M_HEAD")
        .expect("head");
    mem.write(GuestAddress(data_addr + scratch_boundary - 4), b"SCRATCH!")
        .expect("scratch boundary");
    mem.write(
        GuestAddress(data_addr + block::MAX_DATA_BYTES - 10),
        b"BLK8M_TAIL",
    )
    .expect("tail");
    mem.write(GuestAddress(hdr_addr), &encode_blk_hdr(VIRTIO_BLK_T_OUT, 0))
        .expect("hdr");
    mem.write(GuestAddress(status_addr), &[0xff]).expect("st");
    bq.submit_chain(
        &mem,
        0,
        &[
            (hdr_addr, 16, false),
            (data_addr, max_data, false),
            (status_addr, 1, true),
        ],
    );
    mmio_write_u32(&mut bt, REG_QUEUE_NOTIFY, 0, &mem, &irq);
    assert_eq!(bq.pop_used(&mem), Some((0, 1)));
    let mut st = [0u8; 1];
    mem.read(GuestAddress(status_addr), &mut st).expect("st");
    assert_eq!(st[0], VIRTIO_BLK_S_OK);

    // Exact 8 MiB read (total writable = MAX_WRITABLE_BYTES) succeeds and returns written markers.
    mem.write(GuestAddress(data_addr), &[0u8; 10]).expect("clr");
    mem.write(GuestAddress(data_addr + scratch_boundary - 4), &[0u8; 8])
        .expect("clr scratch");
    mem.write(
        GuestAddress(data_addr + block::MAX_DATA_BYTES - 10),
        &[0u8; 10],
    )
    .expect("clr");
    mem.write(GuestAddress(hdr_addr), &encode_blk_hdr(VIRTIO_BLK_T_IN, 0))
        .expect("hdr");
    mem.write(GuestAddress(status_addr), &[0xff]).expect("st");
    bq.submit_chain(
        &mem,
        0,
        &[
            (hdr_addr, 16, false),
            (data_addr, max_data, true),
            (status_addr, 1, true),
        ],
    );
    mmio_write_u32(&mut bt, REG_QUEUE_NOTIFY, 0, &mem, &irq);
    assert_eq!(
        bq.pop_used(&mem),
        Some((0, block::MAX_WRITABLE_BYTES as u32))
    );
    mem.read(GuestAddress(status_addr), &mut st).expect("st");
    assert_eq!(st[0], VIRTIO_BLK_S_OK);
    let mut check = [0u8; 10];
    mem.read(GuestAddress(data_addr), &mut check).expect("head");
    assert_eq!(&check, b"BLK8M_HEAD");
    let mut check_scratch = [0u8; 8];
    mem.read(
        GuestAddress(data_addr + scratch_boundary - 4),
        &mut check_scratch,
    )
    .expect("scratch");
    assert_eq!(&check_scratch, b"SCRATCH!");
    mem.read(
        GuestAddress(data_addr + block::MAX_DATA_BYTES - 10),
        &mut check,
    )
    .expect("tail");
    assert_eq!(&check, b"BLK8M_TAIL");

    // Write exceeding MAX_DATA_BYTES by 512 bytes (readable > MAX_READABLE_BYTES) -> DEVICE_NEEDS_RESET.
    let used_before = bq.used_idx(&mem);
    mem.write(GuestAddress(hdr_addr), &encode_blk_hdr(VIRTIO_BLK_T_OUT, 0))
        .expect("hdr");
    bq.submit_chain(
        &mem,
        0,
        &[
            (hdr_addr, 16, false),
            (data_addr, max_data, false),
            (data_addr + block::MAX_DATA_BYTES, 512, false),
            (status_addr, 1, true),
        ],
    );
    mmio_write_u32(&mut bt, REG_QUEUE_NOTIFY, 0, &mem, &irq);
    assert!(!bt.is_active());
    assert_ne!(bt.status() & STATUS_DEVICE_NEEDS_RESET, 0);
    assert_eq!(bq.used_idx(&mem), used_before);

    // Reset and confirm read exceeding MAX_DATA_BYTES by 512 bytes (writable > MAX_WRITABLE_BYTES) -> DEVICE_NEEDS_RESET.
    bq.reset(&mem);
    bring_up_device(
        &mut bt,
        &mem,
        &irq,
        blk_features,
        &[QueueLayout {
            size: bq.layout.size,
            desc: bq.layout.desc,
            avail: bq.layout.avail,
            used: bq.layout.used,
        }],
    );
    mem.write(GuestAddress(hdr_addr), &encode_blk_hdr(VIRTIO_BLK_T_IN, 0))
        .expect("hdr");
    bq.submit_chain(
        &mem,
        0,
        &[
            (hdr_addr, 16, false),
            (data_addr, max_data, true),
            (data_addr + block::MAX_DATA_BYTES, 512, true),
            (status_addr, 1, true),
        ],
    );
    mmio_write_u32(&mut bt, REG_QUEUE_NOTIFY, 0, &mem, &irq);
    assert!(!bt.is_active());
    assert_ne!(bt.status() & STATUS_DEVICE_NEEDS_RESET, 0);
    assert_eq!(bq.used_idx(&mem), 0);
}

/// Bytes the guest writes to the console reach the host side in order, and bytes the host writes
/// reach the guest, on each of two console devices independently.
#[test]
fn console_carries_bytes_both_ways_on_two_independent_devices() {
    let mem = make_guest_memory(RAM_SIZE);
    let irq_a = TestIrq::new();
    let irq_b = TestIrq::new();

    let (dev_a, handle_a) =
        Console::new(512, 512, console::DEFAULT_INPUT_QUEUE_SIZE).expect("console A");
    let (dev_b, handle_b) = Console::new(512, 512, console::QUEUE_MAX_SIZE).expect("console B");
    let mut ta = MmioTransport::new(Box::new(dev_a)).expect("transport A");
    let mut tb = MmioTransport::new(Box::new(dev_b)).expect("transport B");

    // Verify device ID, feature bits (only VIRTIO_F_VERSION_1), max queue sizes, and zero config.
    for (t, expected_rx_max) in [
        (&mut ta, console::DEFAULT_INPUT_QUEUE_SIZE),
        (&mut tb, console::QUEUE_MAX_SIZE),
    ] {
        assert_eq!(mmio_read_u32(t, REG_DEVICE_ID), VIRTIO_ID_CONSOLE);
        mmio_write_u32(t, REG_DEVICE_FEATURES_SEL, 0, &mem, &irq_a);
        assert_eq!(mmio_read_u32(t, REG_DEVICE_FEATURES), 0);
        mmio_write_u32(t, REG_DEVICE_FEATURES_SEL, 1, &mem, &irq_a);
        assert_eq!(
            mmio_read_u32(t, REG_DEVICE_FEATURES),
            (VIRTIO_F_VERSION_1 >> 32) as u32
        );
        for (q_idx, expected_max) in [
            (RX_QUEUE as u32, expected_rx_max),
            (TX_QUEUE as u32, console::QUEUE_MAX_SIZE),
        ] {
            mmio_write_u32(t, REG_QUEUE_SEL, q_idx, &mem, &irq_a);
            assert_eq!(mmio_read_u32(t, REG_QUEUE_NUM_MAX), u32::from(expected_max));
        }
        t.write(REG_CONFIG, &[0xaa; 16], &mem, &irq_a);
        let mut cfg = [0xeeu8; 16];
        t.read(REG_CONFIG, &mut cfg);
        assert_eq!(cfg, [0u8; 16]);
    }

    // Distinct queue regions for device A and device B inside the same GuestMemory.
    // Device B configures its queues at the full console::QUEUE_MAX_SIZE.
    let mut rx_a = DriverQueue::new(QueueLayout {
        size: 16,
        desc: RAM_BASE + 0x1000,
        avail: RAM_BASE + 0x2000,
        used: RAM_BASE + 0x3000,
    });
    let mut tx_a = DriverQueue::new(QueueLayout {
        size: 16,
        desc: RAM_BASE + 0x4000,
        avail: RAM_BASE + 0x5000,
        used: RAM_BASE + 0x6000,
    });
    let mut rx_b = DriverQueue::new(QueueLayout {
        size: console::QUEUE_MAX_SIZE,
        desc: RAM_BASE + 0x7000,
        avail: RAM_BASE + 0x8000,
        used: RAM_BASE + 0x9000,
    });
    let mut tx_b = DriverQueue::new(QueueLayout {
        size: console::QUEUE_MAX_SIZE,
        desc: RAM_BASE + 0xa000,
        avail: RAM_BASE + 0xb000,
        used: RAM_BASE + 0xc000,
    });
    for q in [&mut rx_a, &mut tx_a, &mut rx_b, &mut tx_b] {
        q.reset(&mem);
    }

    // Queue input for device A BEFORE device A is even activated or offered any RX chain.
    let prequeued_a = b"pre-queued-for-console-A: 0123456789abcdef";
    assert_eq!(handle_a.write_input(prequeued_a), prequeued_a.len());
    ta.host_event(&mem, &irq_a); // inactive -> no-op

    bring_up_device(
        &mut ta,
        &mem,
        &irq_a,
        VIRTIO_F_VERSION_1,
        &[
            QueueLayout {
                size: rx_a.layout.size,
                desc: rx_a.layout.desc,
                avail: rx_a.layout.avail,
                used: rx_a.layout.used,
            },
            QueueLayout {
                size: tx_a.layout.size,
                desc: tx_a.layout.desc,
                avail: tx_a.layout.avail,
                used: tx_a.layout.used,
            },
        ],
    );
    bring_up_device(
        &mut tb,
        &mem,
        &irq_b,
        VIRTIO_F_VERSION_1,
        &[
            QueueLayout {
                size: rx_b.layout.size,
                desc: rx_b.layout.desc,
                avail: rx_b.layout.avail,
                used: rx_b.layout.used,
            },
            QueueLayout {
                size: tx_b.layout.size,
                desc: tx_b.layout.desc,
                avail: tx_b.layout.avail,
                used: tx_b.layout.used,
            },
        ],
    );

    // Guest A transmits across 3 descriptors; Guest B transmits across 2 descriptors.
    let tx_a_p0 = RAM_BASE + 0x1_0000;
    let tx_a_p1 = RAM_BASE + 0x1_0100;
    let tx_a_p2 = RAM_BASE + 0x1_0200;
    mem.write(GuestAddress(tx_a_p0), b"alpha-").expect("a0");
    mem.write(GuestAddress(tx_a_p1), b"spans-three-")
        .expect("a1");
    mem.write(GuestAddress(tx_a_p2), b"descriptors!")
        .expect("a2");
    tx_a.submit_chain(
        &mem,
        0,
        &[
            (tx_a_p0, 6, false),
            (tx_a_p1, 12, false),
            (tx_a_p2, 12, false),
        ],
    );

    let tx_b_p0 = RAM_BASE + 0x1_1000;
    let tx_b_p1 = RAM_BASE + 0x1_1100;
    mem.write(GuestAddress(tx_b_p0), b"beta-channel:")
        .expect("b0");
    mem.write(GuestAddress(tx_b_p1), b"isolated-stream")
        .expect("b1");
    tx_b.submit_chain(&mem, 0, &[(tx_b_p0, 13, false), (tx_b_p1, 15, false)]);

    mmio_write_u32(&mut ta, REG_QUEUE_NOTIFY, TX_QUEUE as u32, &mem, &irq_a);
    mmio_write_u32(&mut tb, REG_QUEUE_NOTIFY, TX_QUEUE as u32, &mem, &irq_b);
    assert_eq!(tx_a.pop_used(&mem), Some((0, 0)));
    assert_eq!(tx_b.pop_used(&mem), Some((0, 0)));
    assert_eq!(irq_a.used_count(), 1);
    assert_eq!(irq_b.used_count(), 1);

    let mut out_a = [0u8; 64];
    let na = handle_a.read_output(&mut out_a);
    assert_eq!(&out_a[..na], b"alpha-spans-three-descriptors!");
    assert_eq!(handle_a.read_output(&mut out_a), 0);

    let mut out_b = [0u8; 64];
    let nb = handle_b.read_output(&mut out_b);
    assert_eq!(&out_b[..nb], b"beta-channel:isolated-stream");
    assert_eq!(handle_b.read_output(&mut out_b), 0);

    // Guest A offers an RX chain smaller than `prequeued_a` (16 bytes), then another chain (two
    // descriptors of 16 bytes each) to receive the rest.
    let rx_a_b0 = RAM_BASE + 0x1_2000;
    let rx_a_b1 = RAM_BASE + 0x1_2100;
    let rx_a_b2 = RAM_BASE + 0x1_2200;
    rx_a.submit_chain(&mem, 0, &[(rx_a_b0, 16, true)]);
    mmio_write_u32(&mut ta, REG_QUEUE_NOTIFY, RX_QUEUE as u32, &mem, &irq_a);
    assert_eq!(rx_a.pop_used(&mem), Some((0, 16)));
    let mut got_a = vec![0u8; 16];
    mem.read(GuestAddress(rx_a_b0), &mut got_a).expect("rx a0");

    rx_a.submit_chain(&mem, 1, &[(rx_a_b1, 16, true), (rx_a_b2, 32, true)]);
    mmio_write_u32(&mut ta, REG_QUEUE_NOTIFY, RX_QUEUE as u32, &mem, &irq_a);
    let rem_len = (prequeued_a.len() - 16) as u32;
    assert_eq!(rx_a.pop_used(&mem), Some((1, rem_len)));
    let mut part1 = [0u8; 16];
    let mut part2 = vec![0u8; (rem_len as usize) - 16];
    mem.read(GuestAddress(rx_a_b1), &mut part1).expect("rx a1");
    mem.read(GuestAddress(rx_a_b2), &mut part2).expect("rx a2");
    got_a.extend_from_slice(&part1);
    got_a.extend_from_slice(&part2);
    assert_eq!(got_a.as_slice(), prequeued_a);

    // Guest B offers an RX chain BEFORE host B writes input, then host B writes more bytes than
    // fit in that chain and calls host_event.
    let rx_b_b0 = RAM_BASE + 0x1_3000;
    let rx_b_b1 = RAM_BASE + 0x1_3100;
    rx_b.submit_chain(&mem, 0, &[(rx_b_b0, 10, true)]);
    mmio_write_u32(&mut tb, REG_QUEUE_NOTIFY, RX_QUEUE as u32, &mem, &irq_b);
    // No input yet -> chain not consumed.
    assert_eq!(rx_b.pop_used(&mem), None);

    let input_b = b"host-to-guest-B-exceeds-first-chain";
    assert_eq!(handle_b.write_input(input_b), input_b.len());
    tb.host_event(&mem, &irq_b);
    assert_eq!(rx_b.pop_used(&mem), Some((0, 10)));
    // Device A did not see any of device B's input.
    assert_eq!(handle_a.input_len(), 0);
    assert_eq!(rx_a.pop_used(&mem), None);

    // Offer second chain on B to receive remaining bytes.
    rx_b.submit_chain(&mem, 1, &[(rx_b_b1, 64, true)]);
    mmio_write_u32(&mut tb, REG_QUEUE_NOTIFY, RX_QUEUE as u32, &mem, &irq_b);
    assert_eq!(rx_b.pop_used(&mem), Some((1, (input_b.len() - 10) as u32)));

    let mut got_b = vec![0u8; input_b.len()];
    mem.read(GuestAddress(rx_b_b0), &mut got_b[..10])
        .expect("rx b0");
    mem.read(GuestAddress(rx_b_b1), &mut got_b[10..])
        .expect("rx b1");
    assert_eq!(got_b.as_slice(), input_b);
}

/// Reads, writes and flushes against a backing file return the file's bytes and persist the
/// guest's, including a request that spans several descriptors.
#[test]
fn block_device_reads_writes_and_flushes_a_backing_file() {
    let tmp = TempDir::new("blk-rw");
    let disk_path = tmp.path().join("disk.bin");
    const SECTORS: u64 = 16;
    const DISK_LEN: usize = (SECTORS * 512) as usize;

    let initial: Vec<u8> = (0..DISK_LEN)
        .map(|i| {
            ((i / 512) as u8)
                .wrapping_mul(13)
                .wrapping_add((i & 0xff) as u8)
        })
        .collect();
    {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&disk_path)
            .expect("create backing file");
        f.write_all(&initial).expect("seed backing file");
        f.sync_all().expect("sync seed");
    }

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&disk_path)
        .expect("open backing file");
    let backend = FileBlockBackend::new(file).expect("FileBlockBackend::new");
    let blk = Block::new(backend, false, 32).expect("Block::new");
    let mut t = MmioTransport::new(Box::new(blk)).expect("MmioTransport::new");
    let mem = make_guest_memory(RAM_SIZE);
    let irq = TestIrq::new();

    // Check device ID, features, and config space.
    assert_eq!(mmio_read_u32(&mut t, REG_DEVICE_ID), VIRTIO_ID_BLOCK);
    mmio_write_u32(&mut t, REG_DEVICE_FEATURES_SEL, 0, &mem, &irq);
    assert_eq!(
        mmio_read_u32(&mut t, REG_DEVICE_FEATURES),
        (VIRTIO_BLK_F_SEG_MAX | VIRTIO_BLK_F_FLUSH) as u32
    );
    let mut cfg = [0xffu8; 32];
    t.read(REG_CONFIG, &mut cfg);
    assert_eq!(
        u64::from_le_bytes(cfg[0..8].try_into().expect("cap")),
        SECTORS
    );
    assert_eq!(u32::from_le_bytes(cfg[8..12].try_into().expect("smax")), 0);
    assert_eq!(
        u32::from_le_bytes(cfg[12..16].try_into().expect("seg_max")),
        30
    );
    assert!(cfg[16..].iter().all(|&b| b == 0));

    let mut q = DriverQueue::new(QueueLayout {
        size: 32,
        desc: RAM_BASE + 0x1000,
        avail: RAM_BASE + 0x2000,
        used: RAM_BASE + 0x3000,
    });
    q.reset(&mem);
    bring_up_device(
        &mut t,
        &mem,
        &irq,
        VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_SEG_MAX | VIRTIO_BLK_F_FLUSH,
        &[QueueLayout {
            size: q.layout.size,
            desc: q.layout.desc,
            avail: q.layout.avail,
            used: q.layout.used,
        }],
    );

    let hdr_addr = RAM_BASE + 0x1_0000;
    let buf_addr = RAM_BASE + 0x1_1000;
    let status_addr = RAM_BASE + 0x1_4000;

    // 1. Read sector 2 (512 bytes) and check returned data + used length.
    mem.write(GuestAddress(hdr_addr), &encode_blk_hdr(VIRTIO_BLK_T_IN, 2))
        .expect("hdr");
    mem.write(GuestAddress(status_addr), &[0xff]).expect("st");
    q.submit_chain(
        &mem,
        0,
        &[
            (hdr_addr, 16, false),
            (buf_addr, 512, true),
            (status_addr, 1, true),
        ],
    );
    mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
    assert_eq!(q.pop_used(&mem), Some((0, 513)));
    let mut st = [0u8; 1];
    mem.read(GuestAddress(status_addr), &mut st).expect("st");
    assert_eq!(st[0], VIRTIO_BLK_S_OK);
    let mut read_sec = [0u8; 512];
    mem.read(GuestAddress(buf_addr), &mut read_sec)
        .expect("read sec");
    assert_eq!(read_sec.as_slice(), &initial[1024..1536]);

    // 2. Write 2 sectors (1024 bytes) at sector 4 spanning 3 non-contiguous descriptors, then flush.
    let write_payload: Vec<u8> = (0..1024)
        .map(|i| 0xa0u8.wrapping_add((i % 97) as u8))
        .collect();
    let w0 = RAM_BASE + 0x1_5000;
    let w1 = RAM_BASE + 0x1_6000;
    let w2 = RAM_BASE + 0x1_7000;
    mem.write(GuestAddress(w0), &write_payload[..100])
        .expect("w0");
    mem.write(GuestAddress(w1), &write_payload[100..400])
        .expect("w1");
    mem.write(GuestAddress(w2), &write_payload[400..1024])
        .expect("w2");
    mem.write(GuestAddress(hdr_addr), &encode_blk_hdr(VIRTIO_BLK_T_OUT, 4))
        .expect("hdr");
    mem.write(GuestAddress(status_addr), &[0xff]).expect("st");
    q.submit_chain(
        &mem,
        0,
        &[
            (hdr_addr, 16, false),
            (w0, 100, false),
            (w1, 300, false),
            (w2, 624, false),
            (status_addr, 1, true),
        ],
    );
    mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
    assert_eq!(q.pop_used(&mem), Some((0, 1)));
    mem.read(GuestAddress(status_addr), &mut st).expect("st");
    assert_eq!(st[0], VIRTIO_BLK_S_OK);

    // Flush.
    mem.write(
        GuestAddress(hdr_addr),
        &encode_blk_hdr(VIRTIO_BLK_T_FLUSH, 0),
    )
    .expect("flush hdr");
    mem.write(GuestAddress(status_addr), &[0xff]).expect("st");
    q.submit_chain(&mem, 0, &[(hdr_addr, 16, false), (status_addr, 1, true)]);
    mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
    assert_eq!(q.pop_used(&mem), Some((0, 1)));
    mem.read(GuestAddress(status_addr), &mut st).expect("st");
    assert_eq!(st[0], VIRTIO_BLK_S_OK);

    // Reopen backing file from disk and verify persisted bytes.
    let persisted = fs::read(&disk_path).expect("reopen backing file");
    assert_eq!(persisted.len(), DISK_LEN);
    assert_eq!(&persisted[..4 * 512], &initial[..4 * 512]);
    assert_eq!(&persisted[4 * 512..6 * 512], write_payload.as_slice());
    assert_eq!(&persisted[6 * 512..], &initial[6 * 512..]);

    // 3. Read back sectors 4..6 with the 16-byte header split across 2 descriptors (7 + 9) and
    // writable data + trailing status byte sharing the final descriptor.
    let split_hdr = encode_blk_hdr(VIRTIO_BLK_T_IN, 4);
    let h0 = RAM_BASE + 0x1_8000;
    let h1 = RAM_BASE + 0x1_8100;
    let r0 = RAM_BASE + 0x1_9000;
    let r1 = RAM_BASE + 0x1_a000;
    mem.write(GuestAddress(h0), &split_hdr[..7]).expect("h0");
    mem.write(GuestAddress(h1), &split_hdr[7..]).expect("h1");
    mem.write(GuestAddress(r0), &[0u8; 600]).expect("zero r0");
    mem.write(GuestAddress(r1), &[0xffu8; 425])
        .expect("fill r1");
    q.submit_chain(
        &mem,
        0,
        &[
            (h0, 7, false),
            (h1, 9, false),
            (r0, 600, true),
            (r1, 425, true), // 424 bytes data + 1 trailing status byte
        ],
    );
    mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
    assert_eq!(q.pop_used(&mem), Some((0, 1025)));
    let mut got = [0u8; 1025];
    mem.read(GuestAddress(r0), &mut got[..600]).expect("r0");
    mem.read(GuestAddress(r1), &mut got[600..]).expect("r1");
    assert_eq!(&got[..1024], write_payload.as_slice());
    assert_eq!(got[1024], VIRTIO_BLK_S_OK);

    // 4. VIRTIO_BLK_T_GET_ID returns fixed 20-byte zero-padded identifier and used_len == 21.
    let id_addr = RAM_BASE + 0x1_b000;
    mem.write(
        GuestAddress(hdr_addr),
        &encode_blk_hdr(VIRTIO_BLK_T_GET_ID, 0),
    )
    .expect("id hdr");
    mem.write(GuestAddress(id_addr), &[0xee; VIRTIO_BLK_ID_BYTES])
        .expect("fill id");
    mem.write(GuestAddress(status_addr), &[0xff]).expect("st");
    q.submit_chain(
        &mem,
        0,
        &[
            (hdr_addr, 16, false),
            (id_addr, VIRTIO_BLK_ID_BYTES as u32, true),
            (status_addr, 1, true),
        ],
    );
    mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
    assert_eq!(
        q.pop_used(&mem),
        Some((0, (VIRTIO_BLK_ID_BYTES + 1) as u32))
    );
    let mut got_id = [0u8; VIRTIO_BLK_ID_BYTES];
    mem.read(GuestAddress(id_addr), &mut got_id).expect("id");
    assert_eq!(got_id, BLOCK_DEVICE_ID);
    mem.read(GuestAddress(status_addr), &mut st).expect("st");
    assert_eq!(st[0], VIRTIO_BLK_S_OK);
}

/// A request past the end of the disk, or a write to a read-only disk, completes with an error
/// status and changes nothing.
#[test]
fn block_device_refuses_requests_outside_the_disk_or_against_read_only() {
    let tmp = TempDir::new("blk-bounds");
    let disk_path = tmp.path().join("disk.bin");
    const SCRATCH_SECTORS: u64 = (block::SCRATCH_SIZE as u64) / 512;
    const SECTORS: u64 = SCRATCH_SECTORS + 8;
    const DISK_LEN: usize = (SECTORS * 512) as usize;
    let initial: Vec<u8> = (0..DISK_LEN).map(|i| ((i * 31) ^ 0x5c) as u8).collect();
    fs::write(&disk_path, &initial).expect("seed disk");

    let mem = make_guest_memory(RAM_SIZE);
    let irq = TestIrq::new();

    let hdr_addr = RAM_BASE + 0x1_0000;
    let data_addr = RAM_BASE + 0x1_1000;
    let status_addr = RAM_BASE + 0x1_3000;
    let large_data_addr = RAM_BASE + 0x2_0000;
    let large_write_len = (block::SCRATCH_SIZE + 512) as u32;
    mem.write(GuestAddress(data_addr), &[0x77u8; 2048])
        .expect("seed guest data");
    mem.write(
        GuestAddress(large_data_addr),
        &vec![0x77u8; large_write_len as usize],
    )
    .expect("seed large guest data");

    // Helper: verify disk file is untouched and a valid read of sector 0 still succeeds.
    let verify_intact_and_alive =
        |t: &mut MmioTransport, q: &mut DriverQueue, mem: &GuestMemory, irq: &TestIrq| {
            assert_eq!(
                fs::read(&disk_path).expect("read disk"),
                initial,
                "disk contents changed on refused request"
            );
            mem.write(GuestAddress(hdr_addr), &encode_blk_hdr(VIRTIO_BLK_T_IN, 0))
                .expect("valid read hdr");
            mem.write(GuestAddress(status_addr), &[0xff]).expect("st");
            let read_buf = RAM_BASE + 0x1_4000;
            mem.write(GuestAddress(read_buf), &[0u8; 512]).expect("clr");
            q.submit_chain(
                mem,
                0,
                &[
                    (hdr_addr, 16, false),
                    (read_buf, 512, true),
                    (status_addr, 1, true),
                ],
            );
            mmio_write_u32(t, REG_QUEUE_NOTIFY, 0, mem, irq);
            assert_eq!(q.pop_used(mem), Some((0, 513)));
            let mut st = [0u8; 1];
            mem.read(GuestAddress(status_addr), &mut st).expect("st");
            assert_eq!(st[0], VIRTIO_BLK_S_OK);
            let mut got = [0u8; 512];
            mem.read(GuestAddress(read_buf), &mut got).expect("got");
            assert_eq!(got.as_slice(), &initial[..512]);
        };

    // Part 1: Read-write disk boundary, overflow, alignment, and unknown type checks.
    {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&disk_path)
            .expect("open rw");
        let blk = Block::new(FileBlockBackend::new(file).expect("backend"), false, 16)
            .expect("Block::new");
        let mut t = MmioTransport::new(Box::new(blk)).expect("MmioTransport::new");
        let mut q = DriverQueue::new(QueueLayout {
            size: 16,
            desc: RAM_BASE + 0x1000,
            avail: RAM_BASE + 0x2000,
            used: RAM_BASE + 0x3000,
        });
        q.reset(&mem);
        bring_up_device(
            &mut t,
            &mem,
            &irq,
            VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_SEG_MAX | VIRTIO_BLK_F_FLUSH,
            &[QueueLayout {
                size: q.layout.size,
                desc: q.layout.desc,
                avail: q.layout.avail,
                used: q.layout.used,
            }],
        );

        let bad_cases: &[(&str, u32, u64, u32, bool, u8)] = &[
            (
                "read last sector + 1",
                VIRTIO_BLK_T_IN,
                SECTORS,
                512,
                true,
                VIRTIO_BLK_S_IOERR,
            ),
            (
                "write straddling end",
                VIRTIO_BLK_T_OUT,
                SECTORS - 1,
                1024,
                false,
                VIRTIO_BLK_S_IOERR,
            ),
            (
                "sector * 512 overflow",
                VIRTIO_BLK_T_OUT,
                (u64::MAX / 512) + 1,
                512,
                false,
                VIRTIO_BLK_S_IOERR,
            ),
            (
                "sector * 512 + len overflow",
                VIRTIO_BLK_T_IN,
                u64::MAX / 512,
                512,
                true,
                VIRTIO_BLK_S_IOERR,
            ),
            (
                "read non-multiple of 512",
                VIRTIO_BLK_T_IN,
                0,
                500,
                true,
                VIRTIO_BLK_S_IOERR,
            ),
            (
                "write non-multiple of 512",
                VIRTIO_BLK_T_OUT,
                0,
                513,
                false,
                VIRTIO_BLK_S_IOERR,
            ),
            (
                "unknown request type",
                0x99,
                0,
                512,
                false,
                VIRTIO_BLK_S_UNSUPP,
            ),
        ];

        for &(label, req_type, sector, data_len, data_writable, expected_status) in bad_cases {
            mem.write(GuestAddress(hdr_addr), &encode_blk_hdr(req_type, sector))
                .expect("hdr");
            mem.write(GuestAddress(status_addr), &[0xff]).expect("st");
            q.submit_chain(
                &mem,
                0,
                &[
                    (hdr_addr, 16, false),
                    (data_addr, data_len, data_writable),
                    (status_addr, 1, true),
                ],
            );
            mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
            assert_eq!(q.pop_used(&mem), Some((0, 1)), "{label}: used len");
            let mut st = [0u8; 1];
            mem.read(GuestAddress(status_addr), &mut st).expect("st");
            assert_eq!(st[0], expected_status, "{label}: status");
            verify_intact_and_alive(&mut t, &mut q, &mem, &irq);
        }

        // Write larger than block::SCRATCH_SIZE whose first full chunk lies inside the disk
        // while its tail straddles the end: whole-range validation must stop every byte.
        mem.write(
            GuestAddress(hdr_addr),
            &encode_blk_hdr(VIRTIO_BLK_T_OUT, SECTORS - SCRATCH_SECTORS),
        )
        .expect("large straddling hdr");
        mem.write(GuestAddress(status_addr), &[0xff]).expect("st");
        q.submit_chain(
            &mem,
            0,
            &[
                (hdr_addr, 16, false),
                (large_data_addr, large_write_len, false),
                (status_addr, 1, true),
            ],
        );
        mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
        assert_eq!(q.pop_used(&mem), Some((0, 1)));
        let mut st = [0u8; 1];
        mem.read(GuestAddress(status_addr), &mut st).expect("st");
        assert_eq!(st[0], VIRTIO_BLK_S_IOERR);
        verify_intact_and_alive(&mut t, &mut q, &mem, &irq);
    }

    // Part 2: Read-only disk refuses writes, omits FLUSH, completes RO flush as OK, and recovers via reset.
    {
        let file = OpenOptions::new()
            .read(true)
            .open(&disk_path)
            .expect("open ro");
        let blk = Block::new(FileBlockBackend::new(file).expect("backend"), true, 16)
            .expect("Block::new ro");
        let mut t = MmioTransport::new(Box::new(blk)).expect("MmioTransport::new");

        mmio_write_u32(&mut t, REG_DEVICE_FEATURES_SEL, 0, &mem, &irq);
        let ro_offered = mmio_read_u32(&mut t, REG_DEVICE_FEATURES);
        assert_ne!(ro_offered & (VIRTIO_BLK_F_RO as u32), 0);
        assert_eq!(ro_offered & (VIRTIO_BLK_F_FLUSH as u32), 0);

        let mut q = DriverQueue::new(QueueLayout {
            size: 16,
            desc: RAM_BASE + 0x1000,
            avail: RAM_BASE + 0x2000,
            used: RAM_BASE + 0x3000,
        });
        let ro_features = VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_SEG_MAX | VIRTIO_BLK_F_RO;
        q.reset(&mem);
        bring_up_device(
            &mut t,
            &mem,
            &irq,
            ro_features,
            &[QueueLayout {
                size: q.layout.size,
                desc: q.layout.desc,
                avail: q.layout.avail,
                used: q.layout.used,
            }],
        );

        // Write on read-only disk -> VIRTIO_BLK_S_IOERR.
        mem.write(GuestAddress(hdr_addr), &encode_blk_hdr(VIRTIO_BLK_T_OUT, 0))
            .expect("hdr");
        mem.write(GuestAddress(status_addr), &[0xff]).expect("st");
        q.submit_chain(
            &mem,
            0,
            &[
                (hdr_addr, 16, false),
                (data_addr, 512, false),
                (status_addr, 1, true),
            ],
        );
        mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
        assert_eq!(q.pop_used(&mem), Some((0, 1)));
        let mut st = [0u8; 1];
        mem.read(GuestAddress(status_addr), &mut st).expect("st");
        assert_eq!(st[0], VIRTIO_BLK_S_IOERR);
        verify_intact_and_alive(&mut t, &mut q, &mem, &irq);

        // Flush on read-only disk -> VIRTIO_BLK_S_OK without touching the backend.
        mem.write(
            GuestAddress(hdr_addr),
            &encode_blk_hdr(VIRTIO_BLK_T_FLUSH, 0),
        )
        .expect("hdr");
        mem.write(GuestAddress(status_addr), &[0xff]).expect("st");
        q.submit_chain(&mem, 0, &[(hdr_addr, 16, false), (status_addr, 1, true)]);
        mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
        assert_eq!(q.pop_used(&mem), Some((0, 1)));
        mem.read(GuestAddress(status_addr), &mut st).expect("st");
        assert_eq!(st[0], VIRTIO_BLK_S_OK);
        verify_intact_and_alive(&mut t, &mut q, &mem, &irq);

        // Flush with data on read-only disk -> VIRTIO_BLK_S_IOERR.
        mem.write(
            GuestAddress(hdr_addr),
            &encode_blk_hdr(VIRTIO_BLK_T_FLUSH, 0),
        )
        .expect("hdr");
        mem.write(GuestAddress(status_addr), &[0xff]).expect("st");
        q.submit_chain(
            &mem,
            0,
            &[
                (hdr_addr, 16, false),
                (data_addr, 512, false),
                (status_addr, 1, true),
            ],
        );
        mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
        assert_eq!(q.pop_used(&mem), Some((0, 1)));
        mem.read(GuestAddress(status_addr), &mut st).expect("st");
        assert_eq!(st[0], VIRTIO_BLK_S_IOERR);
        verify_intact_and_alive(&mut t, &mut q, &mem, &irq);

        // Chain with no writable byte -> DEVICE_NEEDS_RESET; reset restores service.
        let cfg_before = irq.config_count();
        mem.write(GuestAddress(hdr_addr), &encode_blk_hdr(VIRTIO_BLK_T_IN, 0))
            .expect("hdr");
        q.submit_chain(&mem, 0, &[(hdr_addr, 16, false)]);
        mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
        assert!(!t.is_active());
        assert_ne!(t.status() & STATUS_DEVICE_NEEDS_RESET, 0);
        assert_ne!(t.interrupt_status() & INTERRUPT_CONFIG, 0);
        assert_eq!(irq.config_count(), cfg_before + 1);

        // Reset and bring up again; valid reads work.
        q.reset(&mem);
        bring_up_device(
            &mut t,
            &mem,
            &irq,
            ro_features,
            &[QueueLayout {
                size: q.layout.size,
                desc: q.layout.desc,
                avail: q.layout.avail,
                used: q.layout.used,
            }],
        );
        assert!(t.is_active());
        verify_intact_and_alive(&mut t, &mut q, &mem, &irq);
    }
}

/// With a running vCPU (this one needs `/dev/kvm`): a guest write to a queue's notify register
/// is handled by the device and answered with an interrupt the guest observes, while the thread
/// that runs the vCPU sees no exit for either.
#[test]
fn queue_notifications_and_interrupts_bypass_the_vcpu_thread() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid notification bypass test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_queue_notifications_and_interrupts_bypass_the_vcpu_thread();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod x86_64_machine_tests {
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Cursor, Read as _, Seek as _, SeekFrom, Write as _};
    use std::os::fd::AsFd as _;
    use std::os::unix::fs::FileExt as _;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Condvar, Mutex, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_kernel_core::{Host as _, PlatformError};
    use rvisor_kernel_platform::kvm::x86_64::{
        X86_64, X86_64BootState, X86_64VcpuConfig, X86_64VmConfig,
    };
    use rvisor_kernel_platform::{
        BackingRegistry, GuestRam, Kvm, LinuxHost, MachineArch, SystemEvent, VmExit,
    };
    use rvisor_protocol::vivid_agent::Client;
    use rvisor_protocol::{WardenExec, WardenExecResult};
    use rvisor_vivid::block::{
        Block, BlockBackend, FileBlockBackend, MAX_REQUESTS_PER_NOTIFY, VIRTIO_BLK_S_OK,
        VIRTIO_BLK_T_IN,
    };
    use rvisor_vivid::console;
    use rvisor_vivid::mmio::{
        INTERRUPT_VRING, REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL, REG_INTERRUPT_ACK,
        REG_INTERRUPT_STATUS, REG_QUEUE_DESC_HIGH, REG_QUEUE_DESC_LOW, REG_QUEUE_DEVICE_HIGH,
        REG_QUEUE_DEVICE_LOW, REG_QUEUE_DRIVER_HIGH, REG_QUEUE_DRIVER_LOW, REG_QUEUE_NOTIFY,
        REG_QUEUE_NUM, REG_QUEUE_READY, REG_QUEUE_SEL, REG_STATUS, STATUS_ACKNOWLEDGE,
        STATUS_DRIVER, STATUS_DRIVER_OK, STATUS_FEATURES_OK,
    };
    use rvisor_vivid::pmem::PMEM_ALIGN;
    use rvisor_vivid::queue::{VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE};
    use rvisor_vivid::x86_64::layout::{
        IOAPIC_ADDR, LAPIC_ADDR, device_memory_start, virtio_mmio_addr,
    };
    use rvisor_vivid::x86_64::{
        ConsoleConfig, ExtraDevices, FatalExit, LazyMapped, MachineConfig, MachineExit, Mapped,
        MappedMemory, MappedPrepare, MappedResolver, X86_64Machine,
    };
    use rvisor_vivid::{EM_X86_64, Error, GuestAddress};

    use super::{TempDir, encode_blk_hdr};

    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/vivid/root_attributes.rs"
    ));

    const BOOT_DEADLINE: Duration = Duration::from_secs(30);
    const RESET_DEADLINE: Duration = Duration::from_secs(30);
    const FAULT_DEADLINE: Duration = Duration::from_secs(10);
    const GUEST_RAM_BYTES: u64 = 256 * 1024 * 1024;
    const MIN_RAM_BYTES: u64 = 32 * 1024 * 1024;

    pub(super) fn kvm_available() -> bool {
        match Kvm::open() {
            Ok(_) => true,
            Err(PlatformError::Unsupported) => {
                eprintln!("skipping Vivid KVM test: /dev/kvm is not available on this host");
                false
            }
            Err(err) => panic!("unexpected Kvm::open() error: {err:?}"),
        }
    }

    pub(super) fn locate_fixture() -> Option<(PathBuf, PathBuf)> {
        if let Some(dir) = std::env::var_os("RVISOR_VIVID_FIXTURE") {
            let base = PathBuf::from(dir);
            let vmlinux = base.join("vmlinux");
            let rootfs = base.join("rootfs.ext4");
            assert!(
                vmlinux.is_file(),
                "RVISOR_VIVID_FIXTURE is set, but {} does not exist",
                vmlinux.display()
            );
            assert!(
                rootfs.is_file(),
                "RVISOR_VIVID_FIXTURE is set, but {} does not exist",
                rootfs.display()
            );
            return Some((vmlinux, rootfs));
        }
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/fixtures/x86_64-vivid");
        let vmlinux = base.join("vmlinux");
        let rootfs = base.join("rootfs.ext4");
        if vmlinux.is_file() && rootfs.is_file() {
            Some((vmlinux, rootfs))
        } else {
            eprintln!(
                "skipping Vivid boot test: RVISOR_VIVID_FIXTURE is unset and {} does not exist",
                base.display()
            );
            None
        }
    }

    fn copy_rootfs(fixture_rootfs: &Path, tag: &str) -> (TempDir, File) {
        let dir = TempDir::new(tag);
        let dst = dir.path().join("rootfs.ext4");
        fs::copy(fixture_rootfs, &dst).expect("copy rootfs.ext4 into temp dir");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&dst)
            .expect("open private rootfs copy");
        (dir, file)
    }

    struct ElfPhdrSpec {
        p_offset: u64,
        p_paddr: u64,
        p_filesz: u64,
        p_memsz: u64,
    }

    fn build_elf64(entry: u64, phdrs: &[ElfPhdrSpec], payload: &[(usize, &[u8])]) -> Vec<u8> {
        const EHDR_SIZE: usize = 64;
        const PHDR_SIZE: usize = 56;
        let mut len = EHDR_SIZE + phdrs.len() * PHDR_SIZE;
        for &(off, bytes) in payload {
            len = len.max(off + bytes.len());
        }
        let mut img = vec![0u8; len];
        img[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        img[4] = 2; // ELFCLASS64
        img[5] = 1; // ELFDATA2LSB
        img[6] = 1; // EV_CURRENT
        img[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        img[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
        img[20..24].copy_from_slice(&1u32.to_le_bytes());
        img[24..32].copy_from_slice(&entry.to_le_bytes());
        img[32..40].copy_from_slice(&(EHDR_SIZE as u64).to_le_bytes());
        img[52..54].copy_from_slice(&(EHDR_SIZE as u16).to_le_bytes());
        img[54..56].copy_from_slice(&(PHDR_SIZE as u16).to_le_bytes());
        img[56..58].copy_from_slice(&(phdrs.len() as u16).to_le_bytes());

        for (i, p) in phdrs.iter().enumerate() {
            let base = EHDR_SIZE + i * PHDR_SIZE;
            img[base..base + 4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
            img[base + 8..base + 16].copy_from_slice(&p.p_offset.to_le_bytes());
            img[base + 16..base + 24].copy_from_slice(&p.p_paddr.to_le_bytes());
            img[base + 24..base + 32].copy_from_slice(&p.p_paddr.to_le_bytes());
            img[base + 32..base + 40].copy_from_slice(&p.p_filesz.to_le_bytes());
            img[base + 40..base + 48].copy_from_slice(&p.p_memsz.to_le_bytes());
        }
        for &(off, bytes) in payload {
            img[off..off + bytes.len()].copy_from_slice(bytes);
        }
        img
    }

    struct Asm64(Vec<u8>);

    impl Asm64 {
        fn new() -> Self {
            Self(Vec::new())
        }

        fn pos(&self) -> usize {
            self.0.len()
        }

        fn push(&mut self, bytes: &[u8]) {
            self.0.extend_from_slice(bytes);
        }

        fn mov_rax_imm64(&mut self, val: u64) {
            self.push(&[0x48, 0xb8]);
            self.push(&val.to_le_bytes());
        }

        fn mov_rcx_imm64(&mut self, val: u64) {
            self.push(&[0x48, 0xb9]);
            self.push(&val.to_le_bytes());
        }

        fn mov_rdx_imm64(&mut self, val: u64) {
            self.push(&[0x48, 0xba]);
            self.push(&val.to_le_bytes());
        }

        fn mov_rsi_imm64(&mut self, val: u64) {
            self.push(&[0x48, 0xbe]);
            self.push(&val.to_le_bytes());
        }

        fn mov_cr3_rax(&mut self) {
            self.push(&[0x0f, 0x22, 0xd8]);
        }

        fn lidt_rax(&mut self) {
            self.push(&[0x0f, 0x01, 0x18]);
        }

        fn mov_dx_imm16(&mut self, val: u16) {
            self.push(&[0x66, 0xba]);
            self.push(&val.to_le_bytes());
        }

        fn mov_al_imm8(&mut self, val: u8) {
            self.push(&[0xb0, val]);
        }

        fn mov_ax_imm16(&mut self, val: u16) {
            self.push(&[0x66, 0xb8]);
            self.push(&val.to_le_bytes());
        }

        fn out_dx_al(&mut self) {
            self.push(&[0xee]);
        }

        fn out_dx_ax(&mut self) {
            self.push(&[0x66, 0xef]);
        }

        fn out_imm8_al(&mut self, port: u8) {
            self.push(&[0xe6, port]);
        }

        fn emit_serial_byte(&mut self, byte: u8) {
            self.mov_dx_imm16(0x3f8);
            self.mov_al_imm8(byte);
            self.out_dx_al();
        }

        fn mov_m32_rax_disp_imm32(&mut self, disp: u32, val: u32) {
            self.push(&[0xc7, 0x80]);
            self.push(&disp.to_le_bytes());
            self.push(&val.to_le_bytes());
        }

        fn mov_eax_m32_rcx_disp(&mut self, disp: u32) {
            self.push(&[0x8b, 0x81]);
            self.push(&disp.to_le_bytes());
        }

        fn mov_m32_rcx_disp_eax(&mut self, disp: u32) {
            self.push(&[0x89, 0x81]);
            self.push(&disp.to_le_bytes());
        }

        fn mov_m32_rdx_eax(&mut self) {
            self.push(&[0x89, 0x02]);
        }

        fn mov_m64_rdx_imm32(&mut self, val: u32) {
            self.push(&[0x48, 0xc7, 0x02]);
            self.push(&val.to_le_bytes());
        }

        fn cmp_m64_rdx_imm8(&mut self, val: u8) {
            self.push(&[0x48, 0x83, 0x3a, val]);
        }

        fn cmp_m16_rax_imm8(&mut self, val: u8) {
            self.push(&[0x66, 0x83, 0x38, val]);
        }

        fn cmp_m8_rax_imm8(&mut self, val: u8) {
            self.push(&[0x80, 0x38, val]);
        }

        fn test_al_imm8(&mut self, mask: u8) {
            self.push(&[0xa8, mask]);
        }

        fn mov_al_m8_rsi(&mut self) {
            self.push(&[0x8a, 0x06]);
        }

        fn inc_rsi(&mut self) {
            self.push(&[0x48, 0xff, 0xc6]);
        }

        fn dec_rcx(&mut self) {
            self.push(&[0x48, 0xff, 0xc9]);
        }

        fn je_placeholder(&mut self) -> usize {
            self.push(&[0x0f, 0x84, 0, 0, 0, 0]);
            self.pos() - 4
        }

        fn jne_placeholder(&mut self) -> usize {
            self.push(&[0x0f, 0x85, 0, 0, 0, 0]);
            self.pos() - 4
        }

        fn jmp_placeholder(&mut self) -> usize {
            self.push(&[0xe9, 0, 0, 0, 0]);
            self.pos() - 4
        }

        fn jmp_back(&mut self, target: usize) {
            self.push(&[0xe9]);
            let next_pos = self.pos() + 4;
            let rel = i32::try_from(target as isize - next_pos as isize).expect("rel32");
            self.push(&rel.to_le_bytes());
        }

        fn jne_back(&mut self, target: usize) {
            self.push(&[0x0f, 0x85]);
            let next_pos = self.pos() + 4;
            let rel = i32::try_from(target as isize - next_pos as isize).expect("rel32");
            self.push(&rel.to_le_bytes());
        }

        fn je_back(&mut self, target: usize) {
            self.push(&[0x0f, 0x84]);
            let next_pos = self.pos() + 4;
            let rel = i32::try_from(target as isize - next_pos as isize).expect("rel32");
            self.push(&rel.to_le_bytes());
        }

        fn jb_back(&mut self, target: usize) {
            self.push(&[0x0f, 0x82]);
            let next_pos = self.pos() + 4;
            let rel = i32::try_from(target as isize - next_pos as isize).expect("rel32");
            self.push(&rel.to_le_bytes());
        }

        fn inc_m64_rax(&mut self) {
            self.push(&[0x48, 0xff, 0x00]);
        }

        fn inc_m64_rdx(&mut self) {
            self.push(&[0x48, 0xff, 0x02]);
        }

        fn mov_ax_m16_rcx(&mut self) {
            self.push(&[0x66, 0x8b, 0x01]);
        }

        fn mov_bx_m16_rdx(&mut self) {
            self.push(&[0x66, 0x8b, 0x1a]);
        }

        fn mov_m16_rdx_ax(&mut self) {
            self.push(&[0x66, 0x89, 0x02]);
        }

        fn sub_ax_bx(&mut self) {
            self.push(&[0x66, 0x29, 0xd8]);
        }

        fn movzx_rax_ax(&mut self) {
            self.push(&[0x48, 0x0f, 0xb7, 0xc0]);
        }

        fn cmp_eax_imm32(&mut self, val: u32) {
            self.push(&[0x3d]);
            self.push(&val.to_le_bytes());
        }

        fn jae_placeholder(&mut self) -> usize {
            self.push(&[0x0f, 0x83, 0, 0, 0, 0]);
            self.pos() - 4
        }

        fn mov_rdi_rax(&mut self) {
            self.push(&[0x48, 0x89, 0xc7]);
        }

        fn mov_rcx_rax(&mut self) {
            self.push(&[0x48, 0x89, 0xc1]);
        }

        fn mov_ax_bx(&mut self) {
            self.push(&[0x66, 0x89, 0xd8]);
        }

        fn cmp_ax_bx(&mut self) {
            self.push(&[0x66, 0x39, 0xd8]);
        }

        fn cmp_bx_di(&mut self) {
            self.push(&[0x66, 0x39, 0xfb]);
        }

        fn movzx_rax_bx(&mut self) {
            self.push(&[0x48, 0x0f, 0xb7, 0xc3]);
        }

        fn and_eax_imm8(&mut self, mask: u8) {
            self.push(&[0x83, 0xe0, mask]);
        }

        fn shl_rax_imm8(&mut self, shift: u8) {
            self.push(&[0x48, 0xc1, 0xe0, shift]);
        }

        fn add_rcx_rax(&mut self) {
            self.push(&[0x48, 0x01, 0xc1]);
        }

        fn add_rsi_rax(&mut self) {
            self.push(&[0x48, 0x01, 0xc6]);
        }

        fn test_rcx_rcx(&mut self) {
            self.push(&[0x48, 0x85, 0xc9]);
        }

        fn inc_bx(&mut self) {
            self.push(&[0x66, 0xff, 0xc3]);
        }

        fn add_m64_rdx_rax(&mut self) {
            self.push(&[0x48, 0x01, 0x02]);
        }

        fn patch(&mut self, fixup_pos: usize, target: usize) {
            let next_pos = fixup_pos + 4;
            let rel = i32::try_from(target as isize - next_pos as isize).expect("rel32");
            self.0[fixup_pos..fixup_pos + 4].copy_from_slice(&rel.to_le_bytes());
        }

        fn emit_apic_and_ioapic_setup(
            &mut self,
            pml4_addr: u64,
            idtr_addr: u64,
            lapic_base: u64,
            ioapic_base: u64,
            blk_irq_line: u32,
            irq_vector: u8,
        ) {
            self.mov_rax_imm64(pml4_addr);
            self.mov_cr3_rax();
            self.mov_rax_imm64(idtr_addr);
            self.lidt_rax();

            // Mask master and slave 8259 PICs so only IOAPIC/LAPIC delivers interrupts.
            self.mov_al_imm8(0xff);
            self.out_imm8_al(0x21);
            self.out_imm8_al(0xa1);

            // Enable Local APIC (SVR = 0x1ff, TPR = 0).
            self.mov_rax_imm64(lapic_base);
            self.mov_m32_rax_disp_imm32(0xf0, 0x1ff);
            self.mov_m32_rax_disp_imm32(0x80, 0);

            // Route block device's GSI (`blk_irq_line`) in IOAPIC to `irq_vector` on APIC ID 0.
            let redtbl_lo = 0x10 + 2 * blk_irq_line;
            let redtbl_hi = redtbl_lo + 1;
            self.mov_rax_imm64(ioapic_base);
            self.mov_m32_rax_disp_imm32(0x00, redtbl_hi);
            self.mov_m32_rax_disp_imm32(0x10, 0);
            self.mov_m32_rax_disp_imm32(0x00, redtbl_lo);
            self.mov_m32_rax_disp_imm32(0x10, u32::from(irq_vector));
        }

        fn emit_virtio_blk_bringup(
            &mut self,
            blk_base: u64,
            queue_num: u32,
            desc_addr: u64,
            avail_addr: u64,
            used_addr: u64,
        ) {
            self.mov_rax_imm64(blk_base);
            self.mov_m32_rax_disp_imm32(REG_STATUS as u32, 0);
            self.mov_m32_rax_disp_imm32(REG_STATUS as u32, STATUS_ACKNOWLEDGE);
            self.mov_m32_rax_disp_imm32(REG_STATUS as u32, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
            self.mov_m32_rax_disp_imm32(REG_DRIVER_FEATURES_SEL as u32, 0);
            self.mov_m32_rax_disp_imm32(REG_DRIVER_FEATURES as u32, 0);
            self.mov_m32_rax_disp_imm32(REG_DRIVER_FEATURES_SEL as u32, 1);
            self.mov_m32_rax_disp_imm32(REG_DRIVER_FEATURES as u32, 1); // VIRTIO_F_VERSION_1
            self.mov_m32_rax_disp_imm32(
                REG_STATUS as u32,
                STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
            );
            self.mov_m32_rax_disp_imm32(REG_QUEUE_SEL as u32, 0);
            self.mov_m32_rax_disp_imm32(REG_QUEUE_NUM as u32, queue_num);
            self.mov_m32_rax_disp_imm32(REG_QUEUE_DESC_LOW as u32, desc_addr as u32);
            self.mov_m32_rax_disp_imm32(REG_QUEUE_DESC_HIGH as u32, (desc_addr >> 32) as u32);
            self.mov_m32_rax_disp_imm32(REG_QUEUE_DRIVER_LOW as u32, avail_addr as u32);
            self.mov_m32_rax_disp_imm32(REG_QUEUE_DRIVER_HIGH as u32, (avail_addr >> 32) as u32);
            self.mov_m32_rax_disp_imm32(REG_QUEUE_DEVICE_LOW as u32, used_addr as u32);
            self.mov_m32_rax_disp_imm32(REG_QUEUE_DEVICE_HIGH as u32, (used_addr >> 32) as u32);
            self.mov_m32_rax_disp_imm32(REG_QUEUE_READY as u32, 1);
            self.mov_m32_rax_disp_imm32(
                REG_STATUS as u32,
                STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
            );
        }

        fn emit_kbd_reset(&mut self) {
            self.mov_al_imm8(0xfe);
            self.out_imm8_al(0x64);
            self.push(&[0xf4]); // hlt
        }

        // Writes a 16-byte 16-bit real-mode counter loop at `ap_code_addr` (page-aligned below
        // 1 MiB) that increments the 64-bit counter at `ap_code_addr + 0x10`, sends INIT + SIPI
        // to APIC ID 1, and waits until the AP counter is non-zero.
        fn emit_start_ap1_counter(&mut self, lapic_base: u64, ap_code_addr: u64) {
            assert_eq!(ap_code_addr & 0xfff, 0);
            let sipi_vec = u32::try_from(ap_code_addr >> 12).expect("SIPI vector");
            // 16-bit real-mode code at CS:0x0000:
            //   2e 66 83 06 10 00 01  -> add dword ptr cs:[0x0010], 1
            //   2e 66 83 16 14 00 00  -> adc dword ptr cs:[0x0014], 0
            //   eb f0                 -> jmp short -16
            const AP_CODE: [u8; 16] = [
                0x2e, 0x66, 0x83, 0x06, 0x10, 0x00, 0x01, 0x2e, 0x66, 0x83, 0x16, 0x14, 0x00, 0x00,
                0xeb, 0xf0,
            ];
            self.mov_rax_imm64(ap_code_addr);
            for (i, chunk) in AP_CODE.as_chunks::<4>().0.iter().enumerate() {
                let word = u32::from_le_bytes(*chunk);
                self.mov_m32_rax_disp_imm32((i * 4) as u32, word);
            }
            self.mov_m32_rax_disp_imm32(0x10, 0);
            self.mov_m32_rax_disp_imm32(0x14, 0);

            self.mov_rax_imm64(lapic_base);
            self.mov_m32_rax_disp_imm32(0x310, 1 << 24);
            self.mov_m32_rax_disp_imm32(0x300, 0x0000_4500); // INIT assert
            self.mov_m32_rax_disp_imm32(0x310, 1 << 24);
            self.mov_m32_rax_disp_imm32(0x300, 0x0000_4600 | sipi_vec); // SIPI

            self.mov_rdx_imm64(ap_code_addr + 0x10);
            let wait_ap = self.pos();
            self.cmp_m64_rdx_imm8(0);
            self.je_back(wait_ap);
        }
    }

    fn query_irq_line(slot: u32) -> Option<u32> {
        let kvm = match Kvm::open() {
            Ok(kvm) => kvm,
            Err(PlatformError::Unsupported) => {
                eprintln!("skipping Vivid KVM test: /dev/kvm is not available on this host");
                return None;
            }
            Err(err) => panic!("unexpected Kvm::open() error: {err:?}"),
        };
        let probe =
            X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).expect("probe X86_64::build");
        Some(X86_64::irq_line(&probe.irqchip, slot).expect("IRQ line for slot"))
    }

    fn query_blk_irq_line() -> Option<u32> {
        query_irq_line(1)
    }

    fn init_identity_page_tables(
        seg: &mut [u8],
        pml4_off: usize,
        pdpt_off: usize,
        pd0_off: usize,
        pd3_off: usize,
        seg_base: u64,
    ) {
        const PAGE_PRESENT_RW: u64 = 0x3;
        const PAGE_2M_RAM: u64 = 0x83; // PRESENT | RW | PSE
        const PAGE_2M_MMIO: u64 = 0x93; // PRESENT | RW | PSE | PCD

        let pdpt_addr = seg_base + pdpt_off as u64;
        let pd0_addr = seg_base + pd0_off as u64;
        let pd3_addr = seg_base + pd3_off as u64;

        seg[pml4_off..pml4_off + 8].copy_from_slice(&(pdpt_addr | PAGE_PRESENT_RW).to_le_bytes());
        seg[pdpt_off..pdpt_off + 8].copy_from_slice(&(pd0_addr | PAGE_PRESENT_RW).to_le_bytes());
        seg[pdpt_off + 3 * 8..pdpt_off + 4 * 8]
            .copy_from_slice(&(pd3_addr | PAGE_PRESENT_RW).to_le_bytes());
        for i in 0u64..512 {
            let entry0 = (i * (2 * 1024 * 1024)) | PAGE_2M_RAM;
            let off0 = pd0_off + (i as usize) * 8;
            seg[off0..off0 + 8].copy_from_slice(&entry0.to_le_bytes());

            let entry3 = (0xc000_0000u64 + i * (2 * 1024 * 1024)) | PAGE_2M_MMIO;
            let off3 = pd3_off + (i as usize) * 8;
            seg[off3..off3 + 8].copy_from_slice(&entry3.to_le_bytes());
        }
    }

    fn install_idt_gate(
        seg: &mut [u8],
        idt_off: usize,
        idtr_off: usize,
        idt_addr: u64,
        vector: u8,
        isr_addr: u64,
    ) {
        let idt_entry_off = idt_off + usize::from(vector) * 16;
        seg[idt_entry_off..idt_entry_off + 2].copy_from_slice(&(isr_addr as u16).to_le_bytes());
        seg[idt_entry_off + 2..idt_entry_off + 4].copy_from_slice(&0x0010u16.to_le_bytes());
        seg[idt_entry_off + 4] = 0;
        seg[idt_entry_off + 5] = 0x8e; // Present | DPL=0 | 64-bit Interrupt Gate
        seg[idt_entry_off + 6..idt_entry_off + 8]
            .copy_from_slice(&((isr_addr >> 16) as u16).to_le_bytes());
        seg[idt_entry_off + 8..idt_entry_off + 12]
            .copy_from_slice(&((isr_addr >> 32) as u32).to_le_bytes());

        seg[idtr_off..idtr_off + 2].copy_from_slice(&((256 * 16 - 1) as u16).to_le_bytes());
        seg[idtr_off + 2..idtr_off + 10].copy_from_slice(&idt_addr.to_le_bytes());
    }

    fn write_vq_desc(
        seg: &mut [u8],
        desc_off: usize,
        index: usize,
        addr: u64,
        len: u32,
        flags: u16,
        next: u16,
    ) {
        let off = desc_off + index * 16;
        seg[off..off + 8].copy_from_slice(&addr.to_le_bytes());
        seg[off + 8..off + 12].copy_from_slice(&len.to_le_bytes());
        seg[off + 12..off + 14].copy_from_slice(&flags.to_le_bytes());
        seg[off + 14..off + 16].copy_from_slice(&next.to_le_bytes());
    }

    pub(super) fn run_queue_notifications_and_interrupts_bypass_the_vcpu_thread() {
        let Some(blk_irq_line) = query_blk_irq_line() else {
            return;
        };

        let blk_base = virtio_mmio_addr(1)
            .expect("virtio-mmio address for block slot 1")
            .raw();
        let ioapic_base = u64::from(IOAPIC_ADDR);
        let lapic_base = u64::from(LAPIC_ADDR);

        // Create a small backing disk in a fresh temporary directory.
        let tmp = TempDir::new("notify-bypass");
        let disk_path = tmp.path().join("disk.img");
        let payload = b"VIVID-IOEVENTFD-BLOCK-PAYLOAD-01";
        let mut disk_contents = vec![0u8; 4096];
        disk_contents[..payload.len()].copy_from_slice(payload);
        {
            let mut f = OpenOptions::new()
                .create(true)
                .truncate(true)
                .read(true)
                .write(true)
                .open(&disk_path)
                .expect("create temp disk");
            f.write_all(&disk_contents).expect("write temp disk");
            f.sync_all().expect("sync temp disk");
        }
        let disk_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&disk_path)
            .expect("open temp disk");

        // Guest image layout: one 48 KiB segment loaded at 0x20_0000.
        const SEG_BASE: u64 = 0x20_0000;
        const SEG_LEN: usize = 0x0c000;
        const CODE_OFF: usize = 0x0000;
        const ISR_OFF: usize = 0x1000;
        const PML4_OFF: usize = 0x2000;
        const PDPT_OFF: usize = 0x3000;
        const PD0_OFF: usize = 0x4000;
        const PD3_OFF: usize = 0x5000;
        const IDT_OFF: usize = 0x6000;
        const DATA_OFF: usize = 0x7000;
        const VQ_DESC_OFF: usize = 0x8000;
        const VQ_AVAIL_OFF: usize = 0x9000;
        const VQ_USED_OFF: usize = 0xa000;
        const BLK_BUF_OFF: usize = 0xb000;

        const CODE_ADDR: u64 = SEG_BASE + CODE_OFF as u64;
        const ISR_ADDR: u64 = SEG_BASE + ISR_OFF as u64;
        const PML4_ADDR: u64 = SEG_BASE + PML4_OFF as u64;
        const IDT_ADDR: u64 = SEG_BASE + IDT_OFF as u64;
        const IDTR_ADDR: u64 = SEG_BASE + DATA_OFF as u64;
        const IRQ_FLAG_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x10;
        const IRQ_STATUS_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x18;
        const VQ_DESC_ADDR: u64 = SEG_BASE + VQ_DESC_OFF as u64;
        const VQ_AVAIL_ADDR: u64 = SEG_BASE + VQ_AVAIL_OFF as u64;
        const VQ_USED_ADDR: u64 = SEG_BASE + VQ_USED_OFF as u64;
        const BLK_REQ_ADDR: u64 = SEG_BASE + BLK_BUF_OFF as u64;
        const BLK_STATUS_ADDR: u64 = SEG_BASE + BLK_BUF_OFF as u64 + 0x100;
        const BLK_DATA_ADDR: u64 = SEG_BASE + BLK_BUF_OFF as u64 + 0x200;

        const IRQ_VECTOR: u8 = 0x40;

        let mut seg = vec![0u8; SEG_LEN];

        // 1. Page tables: identity-map 0..1 GiB (RAM) and 3..4 GiB (virtio-mmio, IOAPIC, LAPIC).
        init_identity_page_tables(&mut seg, PML4_OFF, PDPT_OFF, PD0_OFF, PD3_OFF, SEG_BASE);

        // 2. 64-bit IDT entry for `IRQ_VECTOR` using Vivid's 64-bit code selector (0x10).
        install_idt_gate(&mut seg, IDT_OFF, DATA_OFF, IDT_ADDR, IRQ_VECTOR, ISR_ADDR);

        // 3. Virtqueue 0 descriptor table + pre-published available ring entry for a sector-0 read.
        write_vq_desc(
            &mut seg,
            VQ_DESC_OFF,
            0,
            BLK_REQ_ADDR,
            16,
            VIRTQ_DESC_F_NEXT,
            1,
        );
        write_vq_desc(
            &mut seg,
            VQ_DESC_OFF,
            1,
            BLK_DATA_ADDR,
            512,
            VIRTQ_DESC_F_WRITE | VIRTQ_DESC_F_NEXT,
            2,
        );
        write_vq_desc(
            &mut seg,
            VQ_DESC_OFF,
            2,
            BLK_STATUS_ADDR,
            1,
            VIRTQ_DESC_F_WRITE,
            0,
        );

        // avail.flags = 0, avail.idx = 1, avail.ring[0] = 0.
        seg[VQ_AVAIL_OFF + 2..VQ_AVAIL_OFF + 4].copy_from_slice(&1u16.to_le_bytes());
        seg[VQ_AVAIL_OFF + 4..VQ_AVAIL_OFF + 6].copy_from_slice(&0u16.to_le_bytes());

        // Request header (VIRTIO_BLK_T_IN at sector 0) and non-zero initial status byte.
        seg[BLK_BUF_OFF..BLK_BUF_OFF + 16].copy_from_slice(&encode_blk_hdr(VIRTIO_BLK_T_IN, 0));
        seg[BLK_BUF_OFF + 0x100] = 0xff;

        // 4. Interrupt handler at `ISR_ADDR`: reads InterruptStatus, writes InterruptACK, sends
        // LAPIC EOI, reports 'I' (or '!' if INTERRUPT_VRING was not set) on 8250, sets IRQ_FLAG.
        let mut isr = Asm64::new();
        isr.push(&[0x50, 0x51, 0x52]); // push rax; push rcx; push rdx
        isr.mov_rcx_imm64(blk_base);
        isr.mov_eax_m32_rcx_disp(REG_INTERRUPT_STATUS as u32);
        isr.mov_rdx_imm64(IRQ_STATUS_ADDR);
        isr.mov_m32_rdx_eax();
        isr.mov_m32_rcx_disp_eax(REG_INTERRUPT_ACK as u32);
        // Save InterruptStatus bit check before clobbering eax.
        isr.test_al_imm8(INTERRUPT_VRING as u8);
        let jz_bad_irq = isr.je_placeholder();
        isr.emit_serial_byte(b'I');
        let jmp_after_report = isr.jmp_placeholder();
        let bad_irq_pos = isr.pos();
        isr.patch(jz_bad_irq, bad_irq_pos);
        isr.emit_serial_byte(b'!');
        let after_report_pos = isr.pos();
        isr.patch(jmp_after_report, after_report_pos);
        isr.emit_serial_byte(b'\n');
        // LAPIC EOI.
        isr.mov_rax_imm64(lapic_base);
        isr.mov_m32_rax_disp_imm32(0xb0, 0);
        // Mark interrupt handled.
        isr.mov_rdx_imm64(IRQ_FLAG_ADDR);
        isr.mov_m64_rdx_imm32(1);
        isr.push(&[0x5a, 0x59, 0x58, 0x48, 0xcf]); // pop rdx; pop rcx; pop rax; iretq
        assert!(isr.0.len() <= 0x1000);
        seg[ISR_OFF..ISR_OFF + isr.0.len()].copy_from_slice(&isr.0);

        // 5. Main guest code at `CODE_ADDR`.
        let mut code = Asm64::new();
        code.emit_apic_and_ioapic_setup(
            PML4_ADDR,
            IDTR_ADDR,
            lapic_base,
            ioapic_base,
            blk_irq_line,
            IRQ_VECTOR,
        );
        code.emit_virtio_blk_bringup(blk_base, 8, VQ_DESC_ADDR, VQ_AVAIL_ADDR, VQ_USED_ADDR);

        // 4-byte write to `REG_QUEUE_NOTIFY` — intercepted by `ioeventfd` with no vCPU exit.
        code.mov_m32_rax_disp_imm32(REG_QUEUE_NOTIFY as u32, 0);

        // Wait for the interrupt handler to run (race-free `cli; cmp; jne; sti; hlt; jmp`).
        code.mov_rdx_imm64(IRQ_FLAG_ADDR);
        let wait_loop = code.pos();
        code.push(&[0xfa]); // cli
        code.cmp_m64_rdx_imm8(0);
        let jne_after_irq = code.jne_placeholder();
        code.push(&[0xfb, 0xf4]); // sti; hlt
        code.jmp_back(wait_loop);
        let after_irq = code.pos();
        code.patch(jne_after_irq, after_irq);
        code.push(&[0xfa]); // cli

        // Verify used.idx == 1 and block status == VIRTIO_BLK_S_OK (0).
        code.mov_rax_imm64(VQ_USED_ADDR + 2);
        code.cmp_m16_rax_imm8(1);
        let jne_bad_used = code.jne_placeholder();

        code.mov_rax_imm64(BLK_STATUS_ADDR);
        code.cmp_m8_rax_imm8(0);
        let jne_bad_status = code.jne_placeholder();

        // Emit "D:" + payload bytes read from disk + "\n" on 8250.
        code.emit_serial_byte(b'D');
        code.emit_serial_byte(b':');
        code.mov_rsi_imm64(BLK_DATA_ADDR);
        code.mov_rcx_imm64(payload.len() as u64);
        code.mov_dx_imm16(0x3f8);
        let tx_loop = code.pos();
        code.mov_al_m8_rsi();
        code.out_dx_al();
        code.inc_rsi();
        code.dec_rcx();
        code.jne_back(tx_loop);
        code.emit_serial_byte(b'\n');
        let jmp_reset = code.jmp_placeholder();

        let bad_used_pos = code.pos();
        code.patch(jne_bad_used, bad_used_pos);
        code.emit_serial_byte(b'U');
        code.emit_serial_byte(b'\n');
        let jmp_reset2 = code.jmp_placeholder();

        let bad_status_pos = code.pos();
        code.patch(jne_bad_status, bad_status_pos);
        code.emit_serial_byte(b'S');
        code.emit_serial_byte(b'\n');

        // Reset via keyboard controller port 0x64 = 0xfe.
        let reset_pos = code.pos();
        code.patch(jmp_reset, reset_pos);
        code.patch(jmp_reset2, reset_pos);
        code.emit_kbd_reset();
        assert!(code.0.len() <= 0x1000);
        seg[CODE_OFF..CODE_OFF + code.0.len()].copy_from_slice(&code.0);

        let elf = build_elf64(
            CODE_ADDR,
            &[ElfPhdrSpec {
                p_offset: 0x200,
                p_paddr: SEG_BASE,
                p_filesz: seg.len() as u64,
                p_memsz: seg.len() as u64,
            }],
            &[(0x200, &seg)],
        );

        let backend = FileBlockBackend::new(disk_file).expect("FileBlockBackend::new");
        let block =
            Block::new(Box::new(backend) as Box<dyn BlockBackend>, true, 64).expect("Block::new");

        let deadline = Instant::now() + FAULT_DEADLINE;
        let mut machine = X86_64Machine::start(
            MachineConfig {
                ram_bytes: MIN_RAM_BYTES,
                vcpus: 1,
                initrd: None,
                extra_cmdline: String::new(),
                console: ConsoleConfig {
                    output_capacity: 4096,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(block),
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut Cursor::new(elf),
        )
        .expect("start notify-bypass guest");

        // Read the expected payload directly from the backing disk file to compare against what
        // the guest reported reading.
        let mut expected_from_disk = vec![0u8; payload.len()];
        {
            let mut verify_file = File::open(&disk_path).expect("reopen temp disk");
            verify_file
                .seek(SeekFrom::Start(0))
                .expect("seek temp disk");
            verify_file
                .read_exact(&mut expected_from_disk)
                .expect("read temp disk");
        }
        let mut expected_data_report = Vec::with_capacity(2 + expected_from_disk.len() + 1);
        expected_data_report.extend_from_slice(b"D:");
        expected_data_report.extend_from_slice(&expected_from_disk);
        expected_data_report.push(b'\n');

        let saw_irq = machine.wait_serial(b"I\n", deadline);
        let saw_data = machine.wait_serial(&expected_data_report, deadline);
        let exit = machine.wait_exit(deadline);
        let counters = machine.exit_counters();
        let serial_snap = machine.serial_output().snapshot();

        assert!(
            saw_irq,
            "guest did not report virtio-blk interrupt on 8250 (exit={exit:?}, serial={:?})",
            String::from_utf8_lossy(&serial_snap)
        );
        assert!(
            saw_data,
            "guest did not report disk payload on 8250 (exit={exit:?}, serial={:?})",
            String::from_utf8_lossy(&serial_snap)
        );
        assert_eq!(
            exit,
            Some(MachineExit::Reset),
            "guest must end with MachineExit::Reset (serial={:?})",
            String::from_utf8_lossy(&serial_snap)
        );
        assert_eq!(
            counters.queue_notify_exits, 0,
            "QueueNotify write must bypass vCPU thread via ioeventfd (counters={counters:?})"
        );
        assert!(
            counters.mmio_exits > 0,
            "virtio-mmio setup and InterruptACK must still produce MMIO exits (counters={counters:?})"
        );
    }

    const INITRD_MARKER: &str = "VIVID-INITRD-INIT";

    fn initrd_init_elf() -> Vec<u8> {
        let base = 0x400000;
        let mut code = Asm64::new();
        code.push(INITRD_MARKER.as_bytes());
        code.push(b"\n");
        let len = code.pos() as u64;
        code.mov_rax_imm64(1); // write(1, marker, len)
        code.mov_rdi_rax();
        code.mov_rsi_imm64(base);
        code.mov_rdx_imm64(len);
        code.push(&[0x0f, 0x05]);
        let wait = code.pos();
        code.mov_rax_imm64(34); // pause()
        code.push(&[0x0f, 0x05]);
        code.jmp_back(wait);

        let segment = ElfPhdrSpec {
            p_offset: 4096,
            p_paddr: base,
            p_filesz: code.pos() as u64,
            p_memsz: code.pos() as u64,
        };
        let mut elf = build_elf64(base + len, &[segment], &[(4096, &code.0)]);
        elf[68..72].copy_from_slice(&5u32.to_le_bytes()); // PT_LOAD flags: read and execute
        elf
    }

    fn newc_entry(out: &mut Vec<u8>, name: &str, mode: u32, rdev: (u32, u32), data: &[u8]) {
        let ino = out.len() as u32 + 1;
        out.extend_from_slice(b"070701");
        for field in [
            ino,
            mode,
            0,
            0,
            1,
            0,
            data.len() as u32,
            0,
            0,
            rdev.0,
            rdev.1,
            name.len() as u32 + 1,
            0,
        ] {
            write!(out, "{field:08x}").unwrap();
        }
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        out.resize(out.len().next_multiple_of(4), 0);
        out.extend_from_slice(data);
        out.resize(out.len().next_multiple_of(4), 0);
    }

    pub(super) fn boot_initial_ram_disk(with_root_disk: bool, with_init: bool) {
        if !kvm_available() {
            return;
        }
        let Some((kernel, rootfs)) = locate_fixture() else {
            return;
        };
        let config = fs::read_to_string(kernel.with_file_name("kernel.config"))
            .expect("read Vivid fixture kernel.config");
        assert!(
            config.lines().any(|line| line == "CONFIG_BLK_DEV_INITRD=y"),
            "Vivid fixture is old: rebuild with CONFIG_BLK_DEV_INITRD=y"
        );

        let tmp = TempDir::new("initrd");
        let mut archive = Vec::new();
        newc_entry(&mut archive, "dev", 0o040755, (0, 0), &[]);
        newc_entry(&mut archive, "dev/console", 0o020600, (5, 1), &[]);
        let root_disk = with_root_disk.then(|| {
            let path = tmp.path().join("rootfs.ext4");
            fs::copy(rootfs, &path).expect("copy root disk");
            file_disk(open_disk(&path, true), false)
        });
        let marker = if with_init {
            newc_entry(&mut archive, "init", 0o100755, (0, 0), &initrd_init_elf());
            INITRD_MARKER
        } else {
            "VIVID-FIXTURE-READY"
        };
        newc_entry(&mut archive, "TRAILER!!!", 0, (0, 0), &[]);
        let mut machine = X86_64Machine::start(
            MachineConfig {
                ram_bytes: GUEST_RAM_BYTES,
                vcpus: 1,
                initrd: Some(archive),
                extra_cmdline: String::from("init=/sbin/vivid-init"),
                console: ConsoleConfig {
                    output_capacity: 64 * 1024,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk,
                output_capacity: 0,
                agent_channel: None,
                extra: ExtraDevices::default(),
            },
            &mut File::open(kernel).expect("open vmlinux"),
        )
        .expect("boot with initial RAM disk");
        if !machine.wait_console(marker.as_bytes(), Instant::now() + BOOT_DEADLINE) {
            guest_failure(machine, &format!("guest did not print {marker}"));
        }
        assert_eq!(machine.stop(), MachineExit::Stopped);
    }

    pub(super) fn run_linux_boots_to_user_space() {
        if !kvm_available() {
            return;
        }
        let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
            return;
        };

        // Boot 1: 256 MiB, 1 vCPU, wait for VIVID-FIXTURE-READY on the virtio console.
        {
            let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "boot");
            let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
            let block = Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256)
                .expect("Block::new");
            let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");

            let t0 = Instant::now();
            let mut machine = X86_64Machine::start(
                MachineConfig {
                    ram_bytes: GUEST_RAM_BYTES,
                    vcpus: 1,
                    initrd: None,
                    extra_cmdline: String::from("init=/sbin/vivid-init"),
                    console: ConsoleConfig {
                        output_capacity: 64 * 1024,
                        input_capacity: 4096,
                        input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                    },
                    root_disk: Some(block),
                    output_capacity: 0,
                    agent_channel: None,
                    extra: Default::default(),
                },
                &mut kernel,
            )
            .expect("X86_64Machine::start");

            let saw_ready = machine.wait_console(b"VIVID-FIXTURE-READY", t0 + BOOT_DEADLINE);
            let elapsed = t0.elapsed();
            if !saw_ready {
                let hvc =
                    String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
                let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
                let exit = machine.stop();
                panic!(
                    "guest did not print VIVID-FIXTURE-READY on virtio console within \
                     {BOOT_DEADLINE:?} (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}"
                );
            }
            eprintln!("vivid 1-vCPU boot to VIVID-FIXTURE-READY: {elapsed:?}");
            assert_eq!(machine.stop(), MachineExit::Stopped);
            let counters = machine.exit_counters();
            assert_eq!(
                counters.queue_notify_exits, 0,
                "Linux boot must have zero QueueNotify vCPU exits (counters={counters:?})"
            );
            assert!(
                counters.mmio_exits > 0,
                "Linux boot must have non-zero MMIO exits (counters={counters:?})"
            );
        }

        // Boot 2: prove the root filesystem is the virtio block device via vivid.exit=reboot.
        {
            let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "boot-reboot");
            let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
            let block = Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256)
                .expect("Block::new");
            let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");

            let t0 = Instant::now();
            let mut machine = X86_64Machine::start(
                MachineConfig {
                    ram_bytes: GUEST_RAM_BYTES,
                    vcpus: 1,
                    initrd: None,
                    extra_cmdline: String::from("init=/sbin/vivid-init vivid.exit=reboot"),
                    console: ConsoleConfig {
                        output_capacity: 64 * 1024,
                        input_capacity: 4096,
                        input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                    },
                    root_disk: Some(block),
                    output_capacity: 0,
                    agent_channel: None,
                    extra: Default::default(),
                },
                &mut kernel,
            )
            .expect("X86_64Machine::start (reboot)");

            let saw_ready = machine.wait_console(b"VIVID-FIXTURE-READY", t0 + BOOT_DEADLINE);
            let exit = machine.wait_exit(Instant::now() + RESET_DEADLINE);
            if !saw_ready || exit != Some(MachineExit::Reset) {
                let hvc =
                    String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
                let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
                let _ = machine.stop();
                panic!(
                    "expected VIVID-FIXTURE-READY and MachineExit::Reset \
                     (saw_ready={saw_ready}, exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}"
                );
            }
            let counters = machine.exit_counters();
            assert_eq!(
                counters.queue_notify_exits, 0,
                "Linux boot+reboot must have zero QueueNotify vCPU exits (counters={counters:?})"
            );
            assert!(
                counters.mmio_exits > 0,
                "Linux boot+reboot must have non-zero MMIO exits (counters={counters:?})"
            );
            eprintln!("vivid 1-vCPU boot+reboot completed in {:?}", t0.elapsed());
        }
    }

    pub(super) fn run_every_configured_vcpu_comes_online() {
        if !kvm_available() {
            return;
        }
        let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
            return;
        };

        let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "smp4");
        let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
        let block =
            Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
        let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");

        let t0 = Instant::now();
        let mut machine = X86_64Machine::start(
            MachineConfig {
                ram_bytes: GUEST_RAM_BYTES,
                vcpus: 4,
                initrd: None,
                extra_cmdline: String::from(
                    "console=ttyS0 console=hvc0 init=/sbin/vivid-init vivid.exit=reboot",
                ),
                console: ConsoleConfig {
                    output_capacity: 64 * 1024,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(block),
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut kernel,
        )
        .expect("X86_64Machine::start (4 vCPUs)");

        // Linux's virtio_console registers hvc0 after SMP bring-up and drops the printk replay
        // because init_port_console calls hvc_alloc before adding the port to pdrvdata.consoles;
        // capture early boot on the 8250 (ttyS0) while keeping hvc0 as /dev/console.
        let saw_smp = machine.wait_serial(b"smp: Brought up 1 node, 4 CPUs", t0 + BOOT_DEADLINE);
        let saw_ready = machine.wait_console(b"VIVID-FIXTURE-READY", t0 + BOOT_DEADLINE);
        let exit = machine.wait_exit(Instant::now() + RESET_DEADLINE);
        // Without it the guest has no kvm-clock and calibrates against the PIT.
        let saw_kvm = machine.wait_serial(b"Hypervisor detected: KVM", Instant::now());
        if !saw_smp || !saw_ready || !saw_kvm || exit != Some(MachineExit::Reset) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let _ = machine.stop();
            panic!(
                "4-vCPU guest check failed (saw_smp={saw_smp}, saw_ready={saw_ready}, \
                 saw_kvm={saw_kvm}, exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}"
            );
        }
        let counters = machine.exit_counters();
        assert_eq!(
            counters.queue_notify_exits, 0,
            "4-vCPU Linux boot must have zero QueueNotify vCPU exits (counters={counters:?})"
        );
        assert!(
            counters.mmio_exits > 0,
            "4-vCPU Linux boot must have non-zero MMIO exits (counters={counters:?})"
        );
        eprintln!(
            "vivid 4-vCPU boot+SMP+reboot completed in {:?}",
            t0.elapsed()
        );
    }

    pub(super) fn run_exec_through_the_agent_channel() {
        if !kvm_available() {
            return;
        }
        let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
            return;
        };

        let manifest_path = rootfs_path.with_file_name("MANIFEST");
        let named = std::env::var_os("RVISOR_VIVID_FIXTURE");
        let manifest = match fs::read_to_string(&manifest_path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound && named.is_none() => {
                eprintln!(
                    "skipping Vivid guest-agent exec test: missing {}",
                    manifest_path.display()
                );
                return;
            }
            result => result.expect("read fixture MANIFEST"),
        };
        if !manifest
            .lines()
            .any(|line| line.starts_with("vivid_agent_sha256="))
        {
            assert!(
                named.is_none(),
                "RVISOR_VIVID_FIXTURE is set, but {} has no guest agent",
                manifest_path.display()
            );
            eprintln!("skipping Vivid guest-agent exec test: fixture has no guest agent");
            return;
        }

        let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "agent-exec");
        let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
        let block =
            Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
        let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");

        let prepared = X86_64Machine::build(
            MachineConfig {
                ram_bytes: GUEST_RAM_BYTES,
                vcpus: 1,
                initrd: None,
                extra_cmdline: String::from("init=/sbin/vivid-init rvisor.agent=/dev/hvc1"),
                console: ConsoleConfig {
                    output_capacity: 64 * 1024,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(block),
                output_capacity: 0,
                agent_channel: Some(Default::default()),
                extra: Default::default(),
            },
            &mut kernel,
        )
        .expect("X86_64Machine::build");

        let socket = prepared
            .take_agent_channel()
            .expect("agent channel socket must be present");
        socket
            .set_read_timeout(Some(BOOT_DEADLINE))
            .expect("set agent read timeout");
        socket
            .set_write_timeout(Some(BOOT_DEADLINE))
            .expect("set agent write timeout");

        let t0 = Instant::now();
        let mut machine = prepared.start().expect("X86_64Machine::start");

        if !machine.wait_console(b"serving on /dev/hvc1", t0 + BOOT_DEADLINE) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let exit = machine.stop();
            panic!(
                "guest agent did not print 'serving on /dev/hvc1' within \
                 {BOOT_DEADLINE:?} (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}"
            );
        }

        let mut client = Client::hello(socket.try_clone().expect("clone agent socket"), socket)
            .expect("agent hello");

        let ok_res = client
            .exec(WardenExec {
                argv: vec![String::from("/bin/echo"), String::from("hello-vivid-agent")],
                env: Vec::new(),
                workdir: None,
                timeout_ms: 10_000,
            })
            .expect("exec echo");
        assert_eq!(
            ok_res,
            WardenExecResult::Exited {
                exit_code: 0,
                stdout: b"hello-vivid-agent\n".to_vec(),
                stderr: Vec::new(),
            }
        );

        let err_res = client
            .exec(WardenExec {
                argv: vec![
                    String::from("/bin/sh"),
                    String::from("-c"),
                    String::from("printf out-bytes; printf err-bytes >&2; exit 42"),
                ],
                env: Vec::new(),
                workdir: None,
                timeout_ms: 10_000,
            })
            .expect("exec non-zero");
        assert_eq!(
            err_res,
            WardenExecResult::Exited {
                exit_code: 42,
                stdout: b"out-bytes".to_vec(),
                stderr: b"err-bytes".to_vec(),
            }
        );

        let env_res = client
            .exec(WardenExec {
                argv: vec![
                    String::from("/bin/sh"),
                    String::from("-c"),
                    String::from("pwd; printf '%s' \"$VIVID_TEST_ENV\""),
                ],
                env: vec![(String::from("VIVID_TEST_ENV"), String::from("ok"))],
                workdir: Some(String::from("/bin")),
                timeout_ms: 10_000,
            })
            .expect("exec env and workdir");
        assert_eq!(
            env_res,
            WardenExecResult::Exited {
                exit_code: 0,
                stdout: b"/bin\nok".to_vec(),
                stderr: Vec::new(),
            }
        );

        assert_eq!(machine.stop(), MachineExit::Stopped);
    }

    pub(super) fn run_guest_reset_and_power_off_are_reported_distinctly() {
        if !kvm_available() {
            return;
        }

        // Part 1: bare-metal ELFs exercise reset (port 0x64 = 0xfe) and ACPI PM1a_CNT S5
        // power-off (port 0x604 = (5 << 10) | (1 << 13) = 0x3400) directly, even without a fixture.
        let reset_exit = {
            let mut a = Asm64::new();
            a.emit_kbd_reset();
            let elf = build_elf64(
                0x10_0000,
                &[ElfPhdrSpec {
                    p_offset: 0x200,
                    p_paddr: 0x10_0000,
                    p_filesz: a.0.len() as u64,
                    p_memsz: 0x1000,
                }],
                &[(0x200, &a.0)],
            );
            let mut machine = X86_64Machine::start(
                MachineConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    vcpus: 1,
                    initrd: None,
                    extra_cmdline: String::new(),
                    console: ConsoleConfig {
                        output_capacity: 4096,
                        input_capacity: 4096,
                        input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                    },
                    root_disk: None,
                    output_capacity: 0,
                    agent_channel: None,
                    extra: Default::default(),
                },
                &mut Cursor::new(elf),
            )
            .expect("start reset guest");

            let exit = machine.wait_exit(Instant::now() + FAULT_DEADLINE);
            assert_eq!(
                exit,
                Some(MachineExit::Reset),
                "keyboard controller 0xfe write must end with MachineExit::Reset"
            );
            exit
        };

        let poweroff_exit = {
            let mut a = Asm64::new();
            // SLP_TYP=5 without SLP_EN (0x1401) must not power off.
            a.mov_dx_imm16(0x604);
            a.mov_ax_imm16(0x1401);
            a.out_dx_ax();
            a.emit_serial_byte(b'A');
            // SLP_EN without SLP_TYP=5 (0x2001) must not power off.
            a.mov_dx_imm16(0x604);
            a.mov_ax_imm16(0x2001);
            a.out_dx_ax();
            a.emit_serial_byte(b'B');
            // SLP_TYP=5 with SLP_EN (0x3401) must power off.
            a.mov_dx_imm16(0x604);
            a.mov_ax_imm16(0x3401);
            a.out_dx_ax();
            a.push(&[0xf4]); // hlt

            let elf = build_elf64(
                0x10_0000,
                &[ElfPhdrSpec {
                    p_offset: 0x200,
                    p_paddr: 0x10_0000,
                    p_filesz: a.0.len() as u64,
                    p_memsz: 0x1000,
                }],
                &[(0x200, &a.0)],
            );
            let mut machine = X86_64Machine::start(
                MachineConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    vcpus: 1,
                    initrd: None,
                    extra_cmdline: String::new(),
                    console: ConsoleConfig {
                        output_capacity: 4096,
                        input_capacity: 4096,
                        input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                    },
                    root_disk: None,
                    output_capacity: 0,
                    agent_channel: None,
                    extra: Default::default(),
                },
                &mut Cursor::new(elf),
            )
            .expect("start poweroff guest");

            let exit = machine.wait_exit(Instant::now() + FAULT_DEADLINE);
            assert_eq!(
                exit,
                Some(MachineExit::PowerOff),
                "ACPI PM1a_CNT S5 write must end with MachineExit::PowerOff"
            );
            assert_eq!(
                machine.serial_output().snapshot(),
                b"AB",
                "non-S5/no-enable PM1a_CNT writes must not exit before S5 write"
            );
            exit
        };
        assert_ne!(reset_exit, poweroff_exit);

        // Part 2: Linux guest fixture poweroff and reboot over the virtio console.
        let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
            return;
        };

        for (tag, cmd, expected_exit) in [
            ("poweroff", "poweroff -f\n", MachineExit::PowerOff),
            ("reboot", "reboot -f\n", MachineExit::Reset),
        ] {
            let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, tag);
            let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
            let block = Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256)
                .expect("Block::new");
            let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");

            let t0 = Instant::now();
            let mut machine = X86_64Machine::start(
                MachineConfig {
                    ram_bytes: GUEST_RAM_BYTES,
                    vcpus: 1,
                    initrd: None,
                    extra_cmdline: String::from("init=/sbin/vivid-init"),
                    console: ConsoleConfig {
                        output_capacity: 64 * 1024,
                        input_capacity: 4096,
                        input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                    },
                    root_disk: Some(block),
                    output_capacity: 0,
                    agent_channel: None,
                    extra: Default::default(),
                },
                &mut kernel,
            )
            .expect("X86_64Machine::start");

            if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + BOOT_DEADLINE) {
                guest_failure(machine, "guest did not print VIVID-FIXTURE-READY");
            }
            let deadline = Instant::now() + BOOT_DEADLINE;
            if !wait_console_after(&machine, b"VIVID-FIXTURE-READY", b"# ", deadline) {
                guest_failure(machine, "guest shell prompt did not appear");
            }
            let exit_deadline = Instant::now() + RESET_DEADLINE;
            write_all_console_input(&machine, cmd.as_bytes(), exit_deadline);
            let exit = machine.wait_exit(exit_deadline);
            if exit != Some(expected_exit.clone()) {
                guest_failure(
                    machine,
                    &format!("command {cmd:?} did not produce {expected_exit:?} (got {exit:?})"),
                );
            }
            machine.stop();
        }
    }

    pub(super) fn run_fatal_exit_and_malformed_images() {
        if !kvm_available() {
            return;
        }

        // 1. Hand-written image that immediately triple-faults (`ud2` with unpopulated IDT).
        {
            let code: [u8; 3] = [0x0f, 0x0b, 0xf4]; // ud2; hlt
            let elf = build_elf64(
                0x10_0000,
                &[ElfPhdrSpec {
                    p_offset: 0x200,
                    p_paddr: 0x10_0000,
                    p_filesz: code.len() as u64,
                    p_memsz: 0x1000,
                }],
                &[(0x200, &code)],
            );
            let mut machine = X86_64Machine::start(
                MachineConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    vcpus: 1,
                    initrd: None,
                    extra_cmdline: String::new(),
                    console: ConsoleConfig {
                        output_capacity: 4096,
                        input_capacity: 4096,
                        input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                    },
                    root_disk: None,
                    output_capacity: 0,
                    agent_channel: None,
                    extra: Default::default(),
                },
                &mut Cursor::new(elf),
            )
            .expect("start triple-fault guest");

            let exit = machine.wait_exit(Instant::now() + FAULT_DEADLINE);
            assert_eq!(
                exit,
                Some(MachineExit::Error {
                    vcpu: 0,
                    exit: FatalExit::VmExit(VmExit::SystemEvent(SystemEvent::Crash)),
                }),
                "triple-faulting guest must end with a crash error on vCPU 0"
            );
        }

        // 2. Segment outside guest RAM.
        {
            let elf = build_elf64(
                MIN_RAM_BYTES,
                &[ElfPhdrSpec {
                    p_offset: 0x200,
                    p_paddr: MIN_RAM_BYTES,
                    p_filesz: 4,
                    p_memsz: 0x1000,
                }],
                &[(0x200, &[0x90; 4])],
            );
            let err = X86_64Machine::start(
                MachineConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    vcpus: 1,
                    initrd: None,
                    extra_cmdline: String::new(),
                    console: ConsoleConfig {
                        output_capacity: 4096,
                        input_capacity: 4096,
                        input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                    },
                    root_disk: None,
                    output_capacity: 0,
                    agent_channel: None,
                    extra: Default::default(),
                },
                &mut Cursor::new(elf),
            )
            .err()
            .expect("segment outside RAM must fail before any vCPU runs");
            assert_eq!(
                err,
                Error::KernelOutsideRam {
                    kernel_start: MIN_RAM_BYTES,
                    kernel_end: MIN_RAM_BYTES + 0x1000,
                }
            );
        }

        // 3. Overlapping segments.
        {
            let elf = build_elf64(
                0x10_0000,
                &[
                    ElfPhdrSpec {
                        p_offset: 0x200,
                        p_paddr: 0x10_0000,
                        p_filesz: 4,
                        p_memsz: 0x2000,
                    },
                    ElfPhdrSpec {
                        p_offset: 0x200,
                        p_paddr: 0x10_1000,
                        p_filesz: 4,
                        p_memsz: 0x2000,
                    },
                ],
                &[(0x200, &[0x90; 4])],
            );
            let err = X86_64Machine::start(
                MachineConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    vcpus: 1,
                    initrd: None,
                    extra_cmdline: String::new(),
                    console: ConsoleConfig {
                        output_capacity: 4096,
                        input_capacity: 4096,
                        input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                    },
                    root_disk: None,
                    output_capacity: 0,
                    agent_channel: None,
                    extra: Default::default(),
                },
                &mut Cursor::new(elf),
            )
            .err()
            .expect("overlapping segments must fail before any vCPU runs");
            assert_eq!(err, Error::ElfOverlappingSegments);
        }

        // 4. Segment below 1 MiB (overlapping boot data).
        {
            let elf = build_elf64(
                0x7000,
                &[ElfPhdrSpec {
                    p_offset: 0x200,
                    p_paddr: 0x7000,
                    p_filesz: 4,
                    p_memsz: 0x1000,
                }],
                &[(0x200, &[0x90; 4])],
            );
            let err = X86_64Machine::start(
                MachineConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    vcpus: 1,
                    initrd: None,
                    extra_cmdline: String::new(),
                    console: ConsoleConfig {
                        output_capacity: 4096,
                        input_capacity: 4096,
                        input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                    },
                    root_disk: None,
                    output_capacity: 0,
                    agent_channel: None,
                    extra: Default::default(),
                },
                &mut Cursor::new(elf),
            )
            .err()
            .expect("segment below 1 MiB must fail before any vCPU runs");
            assert_eq!(
                err,
                Error::ElfSegmentBelowLowest {
                    paddr: 0x7000,
                    lowest: 0x10_0000,
                }
            );
        }

        // 5. Segment whose p_paddr + p_memsz overflows u64.
        {
            let elf = build_elf64(
                u64::MAX - 0x100,
                &[ElfPhdrSpec {
                    p_offset: 0x200,
                    p_paddr: u64::MAX - 0x100,
                    p_filesz: 4,
                    p_memsz: 0x1000,
                }],
                &[(0x200, &[0x90; 4])],
            );
            let err = X86_64Machine::start(
                MachineConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    vcpus: 1,
                    initrd: None,
                    extra_cmdline: String::new(),
                    console: ConsoleConfig {
                        output_capacity: 4096,
                        input_capacity: 4096,
                        input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                    },
                    root_disk: None,
                    output_capacity: 0,
                    agent_channel: None,
                    extra: Default::default(),
                },
                &mut Cursor::new(elf),
            )
            .err()
            .expect("overflowing segment address must fail before any vCPU runs");
            assert_eq!(err, Error::ElfArithmeticOverflow);
        }
    }

    struct HoldGate {
        state: Mutex<(bool, bool)>,
        cv: Condvar,
    }

    impl HoldGate {
        fn new() -> Self {
            Self {
                state: Mutex::new((false, false)),
                cv: Condvar::new(),
            }
        }

        fn enter_and_wait(&self) {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.0 = true;
            self.cv.notify_all();
            while !st.1 {
                st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        }

        fn wait_entered(&self, deadline: Instant) -> bool {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            while !st.0 {
                let now = Instant::now();
                if now >= deadline {
                    return false;
                }
                let (guard, timeout) = self
                    .cv
                    .wait_timeout(st, deadline.saturating_duration_since(now))
                    .unwrap_or_else(|e| e.into_inner());
                st = guard;
                if timeout.timed_out() {
                    return st.0;
                }
            }
            true
        }

        fn release(&self) {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.1 = true;
            self.cv.notify_all();
        }
    }

    struct ReleaseGatesOnDrop(Vec<Arc<HoldGate>>);

    impl Drop for ReleaseGatesOnDrop {
        fn drop(&mut self) {
            for gate in &self.0 {
                gate.release();
            }
        }
    }

    struct HoldBlockBackend {
        disk: Vec<u8>,
        read_counts: Arc<Vec<AtomicUsize>>,
        hold_first: Arc<HoldGate>,
        hold_post_budget: Arc<HoldGate>,
        post_budget_offset: u64,
    }

    impl BlockBackend for HoldBlockBackend {
        fn len(&self) -> u64 {
            self.disk.len() as u64
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            if offset == 0 {
                self.hold_first.enter_and_wait();
            } else if offset == self.post_budget_offset {
                self.hold_post_budget.enter_and_wait();
            }
            let sector = (offset / 512) as usize;
            if let Some(counter) = self.read_counts.get(sector) {
                counter.fetch_add(1, Ordering::AcqRel);
            }
            let off = offset as usize;
            buf.copy_from_slice(&self.disk[off..off + buf.len()]);
            Ok(())
        }

        fn write_at(&self, _offset: u64, _buf: &[u8]) -> io::Result<()> {
            Err(io::Error::other("read-only test backend"))
        }

        fn flush(&self) -> io::Result<()> {
            Ok(())
        }
    }

    fn read_guest_u64(machine: &X86_64Machine, addr: u64) -> u64 {
        let mut buf = [0u8; 8];
        machine
            .read_guest_memory(GuestAddress(addr), &mut buf)
            .expect("read_guest_memory u64");
        u64::from_le_bytes(buf)
    }

    fn read_guest_u16(machine: &X86_64Machine, addr: u64) -> u16 {
        let mut buf = [0u8; 2];
        machine
            .read_guest_memory(GuestAddress(addr), &mut buf)
            .expect("read_guest_memory u16");
        u16::from_le_bytes(buf)
    }

    fn build_two_vcpu_spinner_elf(bsp_counter_addr: u64, ap_code_addr: u64) -> Vec<u8> {
        const SEG_BASE: u64 = 0x20_0000;
        const SEG_LEN: usize = 0x6000;
        const CODE_OFF: usize = 0x0000;
        const PML4_OFF: usize = 0x1000;
        const PDPT_OFF: usize = 0x2000;
        const PD0_OFF: usize = 0x3000;
        const PD3_OFF: usize = 0x4000;

        let mut seg = vec![0u8; SEG_LEN];
        init_identity_page_tables(&mut seg, PML4_OFF, PDPT_OFF, PD0_OFF, PD3_OFF, SEG_BASE);

        let lapic_base = u64::from(LAPIC_ADDR);
        let mut code = Asm64::new();
        code.mov_rax_imm64(SEG_BASE + PML4_OFF as u64);
        code.mov_cr3_rax();
        code.mov_rax_imm64(lapic_base);
        code.mov_m32_rax_disp_imm32(0xf0, 0x1ff);
        code.emit_start_ap1_counter(lapic_base, ap_code_addr);

        code.mov_rax_imm64(bsp_counter_addr);
        let spin = code.pos();
        code.inc_m64_rax();
        code.jmp_back(spin);
        assert!(code.0.len() <= 0x1000);
        seg[CODE_OFF..CODE_OFF + code.0.len()].copy_from_slice(&code.0);

        build_elf64(
            SEG_BASE + CODE_OFF as u64,
            &[ElfPhdrSpec {
                p_offset: 0x200,
                p_paddr: SEG_BASE,
                p_filesz: seg.len() as u64,
                p_memsz: seg.len() as u64,
            }],
            &[(0x200, &seg)],
        )
    }

    pub(super) fn run_pause_stops_every_vcpu_and_device_and_resume_continues() {
        let Some(blk_irq_line) = query_blk_irq_line() else {
            return;
        };

        let blk_base = virtio_mmio_addr(1)
            .expect("virtio-mmio address for block slot 1")
            .raw();
        let ioapic_base = u64::from(IOAPIC_ADDR);
        let lapic_base = u64::from(LAPIC_ADDR);

        const TOTAL_REQS: usize = MAX_REQUESTS_PER_NOTIFY + 4;
        const Q_SIZE: u16 = 64;
        const SENTINEL: u8 = 0xa5;
        const IRQ_VECTOR: u8 = 0x40;

        const AP_CODE_ADDR: u64 = 0x1_0000;
        const AP_COUNTER_ADDR: u64 = AP_CODE_ADDR + 0x10;

        const SEG_BASE: u64 = 0x20_0000;
        const SEG_LEN: usize = 0x1_0000;
        const CODE_OFF: usize = 0x0000;
        const ISR_OFF: usize = 0x1000;
        const PML4_OFF: usize = 0x2000;
        const PDPT_OFF: usize = 0x3000;
        const PD0_OFF: usize = 0x4000;
        const PD3_OFF: usize = 0x5000;
        const IDT_OFF: usize = 0x6000;
        const DATA_OFF: usize = 0x7000;
        const VQ_DESC_OFF: usize = 0x8000;
        const VQ_AVAIL_OFF: usize = 0x9000;
        const VQ_USED_OFF: usize = 0xa000;
        const BLK_HDRS_OFF: usize = 0xb000;
        const BLK_STATUS_OFF: usize = 0xc000;
        const BLK_DATA_OFF: usize = 0xd000;

        const CODE_ADDR: u64 = SEG_BASE + CODE_OFF as u64;
        const ISR_ADDR: u64 = SEG_BASE + ISR_OFF as u64;
        const PML4_ADDR: u64 = SEG_BASE + PML4_OFF as u64;
        const IDT_ADDR: u64 = SEG_BASE + IDT_OFF as u64;
        const IDTR_ADDR: u64 = SEG_BASE + DATA_OFF as u64;
        const BSP_COUNTER_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x10;
        const COMPLETIONS_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x18;
        const IRQ_COUNT_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x20;
        const LAST_USED_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x28;
        const VQ_DESC_ADDR: u64 = SEG_BASE + VQ_DESC_OFF as u64;
        const VQ_AVAIL_ADDR: u64 = SEG_BASE + VQ_AVAIL_OFF as u64;
        const VQ_USED_ADDR: u64 = SEG_BASE + VQ_USED_OFF as u64;
        const BLK_HDRS_ADDR: u64 = SEG_BASE + BLK_HDRS_OFF as u64;
        const BLK_STATUS_ADDR: u64 = SEG_BASE + BLK_STATUS_OFF as u64;
        const BLK_DATA_ADDR: u64 = SEG_BASE + BLK_DATA_OFF as u64;

        let mut disk = vec![0u8; TOTAL_REQS * 512];
        for sec in 0..TOTAL_REQS {
            for b in 0..512 {
                disk[sec * 512 + b] = ((sec * 29 + b * 7 + 1) & 0xff) as u8;
            }
        }

        let mut seg = vec![0u8; SEG_LEN];
        init_identity_page_tables(&mut seg, PML4_OFF, PDPT_OFF, PD0_OFF, PD3_OFF, SEG_BASE);
        install_idt_gate(&mut seg, IDT_OFF, DATA_OFF, IDT_ADDR, IRQ_VECTOR, ISR_ADDR);

        // Pre-publish TOTAL_REQS block read requests (3 descriptors per request).
        for i in 0..TOTAL_REQS {
            let d = i * 3;
            let hdr_off = BLK_HDRS_OFF + i * 16;
            let st_off = BLK_STATUS_OFF + i;
            let data_off = BLK_DATA_OFF + i * 512;

            seg[hdr_off..hdr_off + 16].copy_from_slice(&encode_blk_hdr(VIRTIO_BLK_T_IN, i as u64));
            seg[st_off] = 0xff;
            seg[data_off..data_off + 512].fill(SENTINEL);

            write_vq_desc(
                &mut seg,
                VQ_DESC_OFF,
                d,
                BLK_HDRS_ADDR + (i as u64) * 16,
                16,
                VIRTQ_DESC_F_NEXT,
                (d + 1) as u16,
            );
            write_vq_desc(
                &mut seg,
                VQ_DESC_OFF,
                d + 1,
                BLK_DATA_ADDR + (i as u64) * 512,
                512,
                VIRTQ_DESC_F_WRITE | VIRTQ_DESC_F_NEXT,
                (d + 2) as u16,
            );
            write_vq_desc(
                &mut seg,
                VQ_DESC_OFF,
                d + 2,
                BLK_STATUS_ADDR + (i as u64),
                1,
                VIRTQ_DESC_F_WRITE,
                0,
            );
            let avail_slot_off = VQ_AVAIL_OFF + 4 + i * 2;
            seg[avail_slot_off..avail_slot_off + 2].copy_from_slice(&(d as u16).to_le_bytes());
        }
        seg[VQ_AVAIL_OFF + 2..VQ_AVAIL_OFF + 4].copy_from_slice(&(TOTAL_REQS as u16).to_le_bytes());

        // Interrupt handler: ACK virtio IRQ, count new used-ring completions, send LAPIC EOI.
        let mut isr = Asm64::new();
        isr.push(&[0x50, 0x53, 0x51, 0x52]); // push rax; push rbx; push rcx; push rdx
        isr.mov_rcx_imm64(blk_base);
        isr.mov_eax_m32_rcx_disp(REG_INTERRUPT_STATUS as u32);
        isr.mov_m32_rcx_disp_eax(REG_INTERRUPT_ACK as u32);
        isr.mov_rcx_imm64(VQ_USED_ADDR + 2);
        isr.mov_ax_m16_rcx();
        isr.mov_rdx_imm64(LAST_USED_ADDR);
        isr.mov_bx_m16_rdx();
        isr.mov_m16_rdx_ax();
        isr.sub_ax_bx();
        isr.movzx_rax_ax();
        isr.mov_rdx_imm64(COMPLETIONS_ADDR);
        isr.add_m64_rdx_rax();
        isr.mov_rdx_imm64(IRQ_COUNT_ADDR);
        isr.inc_m64_rdx();
        isr.mov_rax_imm64(lapic_base);
        isr.mov_m32_rax_disp_imm32(0xb0, 0);
        isr.push(&[0x5a, 0x59, 0x5b, 0x58, 0x48, 0xcf]); // pop rdx; pop rcx; pop rbx; pop rax; iretq
        assert!(isr.0.len() <= 0x1000);
        seg[ISR_OFF..ISR_OFF + isr.0.len()].copy_from_slice(&isr.0);

        // Main BSP guest code: bring up APIC/IOAPIC, start AP (vCPU 1), bring up virtio-blk,
        // enable interrupts, ring QueueNotify, spin incrementing BSP_COUNTER until all
        // TOTAL_REQS completions have been observed by the ISR, then reset.
        let mut code = Asm64::new();
        code.emit_apic_and_ioapic_setup(
            PML4_ADDR,
            IDTR_ADDR,
            lapic_base,
            ioapic_base,
            blk_irq_line,
            IRQ_VECTOR,
        );
        code.emit_start_ap1_counter(lapic_base, AP_CODE_ADDR);
        code.emit_virtio_blk_bringup(
            blk_base,
            u32::from(Q_SIZE),
            VQ_DESC_ADDR,
            VQ_AVAIL_ADDR,
            VQ_USED_ADDR,
        );
        code.push(&[0xfb]); // sti
        code.mov_m32_rax_disp_imm32(REG_QUEUE_NOTIFY as u32, 0);
        code.mov_rax_imm64(BSP_COUNTER_ADDR);
        code.mov_rdx_imm64(COMPLETIONS_ADDR);
        let spin_loop = code.pos();
        code.inc_m64_rax();
        code.cmp_m64_rdx_imm8(TOTAL_REQS as u8);
        code.jb_back(spin_loop);
        code.inc_m64_rax();
        code.emit_kbd_reset();
        assert!(code.0.len() <= 0x1000);
        seg[CODE_OFF..CODE_OFF + code.0.len()].copy_from_slice(&code.0);

        let elf = build_elf64(
            CODE_ADDR,
            &[ElfPhdrSpec {
                p_offset: 0x200,
                p_paddr: SEG_BASE,
                p_filesz: seg.len() as u64,
                p_memsz: seg.len() as u64,
            }],
            &[(0x200, &seg)],
        );

        let hold_first = Arc::new(HoldGate::new());
        let hold_post_budget = Arc::new(HoldGate::new());
        let read_counts = Arc::new(
            (0..TOTAL_REQS)
                .map(|_| AtomicUsize::new(0))
                .collect::<Vec<_>>(),
        );

        let backend = HoldBlockBackend {
            disk: disk.clone(),
            read_counts: Arc::clone(&read_counts),
            hold_first: Arc::clone(&hold_first),
            hold_post_budget: Arc::clone(&hold_post_budget),
            post_budget_offset: (MAX_REQUESTS_PER_NOTIFY as u64) * 512,
        };
        let block = Block::new(Box::new(backend) as Box<dyn BlockBackend>, true, Q_SIZE)
            .expect("Block::new");

        let deadline = Instant::now() + FAULT_DEADLINE;
        let mut machine = X86_64Machine::start(
            MachineConfig {
                ram_bytes: MIN_RAM_BYTES,
                vcpus: 2,
                initrd: None,
                extra_cmdline: String::new(),
                console: ConsoleConfig {
                    output_capacity: 4096,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(block),
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut Cursor::new(elf),
        )
        .expect("start 2-vCPU pause/resume guest");
        // Declared after `machine` so unwinding drops the release guard first and unblocks
        // any held backend read before `machine`'s Drop joins the device thread.
        let _release_guard =
            ReleaseGatesOnDrop(vec![Arc::clone(&hold_first), Arc::clone(&hold_post_budget)]);

        // 1. Wait until sector 0 is deterministically in flight and both vCPUs are advancing.
        assert!(
            hold_first.wait_entered(deadline),
            "held block request did not enter backend before deadline"
        );
        while read_guest_u64(&machine, BSP_COUNTER_ADDR) == 0
            || read_guest_u64(&machine, AP_COUNTER_ADDR) == 0
        {
            assert!(
                Instant::now() < deadline,
                "both vCPUs did not advance their counters before deadline"
            );
            thread::sleep(Duration::from_millis(1));
        }

        // Save must be refused before pause.
        assert_eq!(machine.save_state(), Err(Error::NotPaused));
        assert_eq!(machine.save_ram(&mut io::sink()), Err(Error::NotPaused));

        // Call `pause` on another thread while sector 0 is held; confirm it does not return
        // until sector 0 is released.
        let (done_tx, done_rx) = mpsc::channel();
        thread::scope(|s| {
            let pause_handle = s.spawn(|| {
                let res = machine.pause();
                let _ = done_tx.send(res);
            });

            assert!(
                matches!(
                    done_rx.recv_timeout(Duration::from_millis(50)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ),
                "pause must not return while an in-flight block request is still held"
            );

            hold_first.release();
            let pause_res = done_rx
                .recv_timeout(FAULT_DEADLINE)
                .expect("pause did not return after releasing held block request");
            assert_eq!(pause_res, Ok(()));
            pause_handle.join().expect("pause thread join");
        });

        assert!(machine.is_paused());
        // Pausing an already-paused machine is a no-op.
        assert_eq!(machine.pause(), Ok(()));

        // 2. While paused, take 4 samples over 150 ms: counters, used.idx, exit_counters, and
        // unstarted request buffers must not change.
        let paused_bsp = read_guest_u64(&machine, BSP_COUNTER_ADDR);
        let paused_ap = read_guest_u64(&machine, AP_COUNTER_ADDR);
        let paused_used = read_guest_u16(&machine, VQ_USED_ADDR + 2);
        let paused_completions = read_guest_u64(&machine, COMPLETIONS_ADDR);
        let paused_exits = machine.exit_counters();

        assert_eq!(
            usize::from(paused_used),
            MAX_REQUESTS_PER_NOTIFY,
            "first budgeted pass must have completed before pause returned"
        );
        // Requests 0..MAX_REQUESTS_PER_NOTIFY completed into guest RAM.
        for i in 0..MAX_REQUESTS_PER_NOTIFY {
            let mut st = [0u8; 1];
            machine
                .read_guest_memory(GuestAddress(BLK_STATUS_ADDR + i as u64), &mut st)
                .expect("read completed status");
            assert_eq!(st[0], VIRTIO_BLK_S_OK, "request {i} status");
            let mut got = [0u8; 512];
            machine
                .read_guest_memory(GuestAddress(BLK_DATA_ADDR + (i as u64) * 512), &mut got)
                .expect("read completed data");
            assert_eq!(
                got.as_slice(),
                &disk[i * 512..(i + 1) * 512],
                "request {i} data"
            );
        }

        let expected_untouched = [SENTINEL; 512];
        for sample in 0..4 {
            if sample > 0 {
                thread::sleep(Duration::from_millis(50));
            }
            assert_eq!(
                read_guest_u64(&machine, BSP_COUNTER_ADDR),
                paused_bsp,
                "BSP counter changed while paused (sample {sample})"
            );
            assert_eq!(
                read_guest_u64(&machine, AP_COUNTER_ADDR),
                paused_ap,
                "AP counter changed while paused (sample {sample})"
            );
            assert_eq!(
                read_guest_u16(&machine, VQ_USED_ADDR + 2),
                paused_used,
                "used.idx changed while paused (sample {sample})"
            );
            assert_eq!(
                read_guest_u64(&machine, COMPLETIONS_ADDR),
                paused_completions,
                "guest completions changed while paused (sample {sample})"
            );
            assert_eq!(
                machine.exit_counters(),
                paused_exits,
                "exit_counters changed while paused (sample {sample})"
            );
            for i in MAX_REQUESTS_PER_NOTIFY..TOTAL_REQS {
                let mut st = [0u8; 1];
                machine
                    .read_guest_memory(GuestAddress(BLK_STATUS_ADDR + i as u64), &mut st)
                    .expect("read unstarted status");
                assert_eq!(
                    st[0], 0xff,
                    "unstarted request {i} status changed while paused (sample {sample})"
                );
                let mut buf = [0u8; 512];
                machine
                    .read_guest_memory(GuestAddress(BLK_DATA_ADDR + (i as u64) * 512), &mut buf)
                    .expect("read unstarted buffer");
                assert_eq!(
                    buf, expected_untouched,
                    "unstarted request {i} buffer changed while paused (sample {sample})"
                );
            }
        }

        // `wait_exit` deadline returns `None` promptly while paused without ending the machine.
        assert_eq!(
            machine.wait_exit(Instant::now() + Duration::from_millis(25)),
            None
        );
        assert!(machine.is_paused());

        // 3. Saving state and RAM succeeds while paused.
        let blob = machine
            .save_state()
            .expect("save_state must succeed while paused");
        assert!(
            !blob.is_empty(),
            "saved machine state blob must be non-empty"
        );
        let mut ram_bytes_saved = Vec::new();
        machine
            .save_ram(&mut ram_bytes_saved)
            .expect("save_ram must succeed while paused");
        assert_eq!(ram_bytes_saved.len() as u64, MIN_RAM_BYTES);

        // 4. Resume: notification kept in the block notify EventFd starts pass 2 without a
        // further guest QueueNotify; save is refused after resume; both counters advance;
        // every request completes exactly once; guest resets cleanly.
        machine.resume();
        assert!(!machine.is_paused());
        // Resuming a non-paused machine is a no-op.
        machine.resume();

        let resume_deadline = Instant::now() + FAULT_DEADLINE;
        assert!(
            hold_post_budget.wait_entered(resume_deadline),
            "post-budget block request was not serviced after resume without another QueueNotify"
        );
        assert_eq!(machine.save_state(), Err(Error::NotPaused));
        assert_eq!(machine.save_ram(&mut io::sink()), Err(Error::NotPaused));

        // AP makes no MMIO accesses so it advances even while the block transport lock is held
        // by `hold_post_budget`. BSP may be waiting on the block transport lock inside its ISR
        // (`REG_INTERRUPT_STATUS`), so release `hold_post_budget` before checking BSP's counter.
        while read_guest_u64(&machine, AP_COUNTER_ADDR) <= paused_ap {
            assert!(
                Instant::now() < resume_deadline,
                "AP vCPU did not advance after resume"
            );
            thread::sleep(Duration::from_millis(1));
        }

        hold_post_budget.release();
        let exit = machine.wait_exit(Instant::now() + FAULT_DEADLINE);
        assert_eq!(exit, Some(MachineExit::Reset));
        assert!(
            read_guest_u64(&machine, BSP_COUNTER_ADDR) > paused_bsp,
            "BSP vCPU did not advance after resume"
        );
        assert!(
            read_guest_u64(&machine, AP_COUNTER_ADDR) > paused_ap,
            "AP vCPU did not advance after resume"
        );

        assert_eq!(
            usize::from(read_guest_u16(&machine, VQ_USED_ADDR + 2)),
            TOTAL_REQS
        );
        assert_eq!(
            read_guest_u64(&machine, COMPLETIONS_ADDR),
            TOTAL_REQS as u64
        );
        assert!(read_guest_u64(&machine, IRQ_COUNT_ADDR) >= 1);
        for i in 0..TOTAL_REQS {
            let mut st = [0u8; 1];
            machine
                .read_guest_memory(GuestAddress(BLK_STATUS_ADDR + i as u64), &mut st)
                .expect("read final status");
            assert_eq!(st[0], VIRTIO_BLK_S_OK, "final status for request {i}");
            let mut got = [0u8; 512];
            machine
                .read_guest_memory(GuestAddress(BLK_DATA_ADDR + (i as u64) * 512), &mut got)
                .expect("read final data");
            assert_eq!(
                got.as_slice(),
                &disk[i * 512..(i + 1) * 512],
                "final data for request {i}"
            );
            assert_eq!(
                read_counts[i].load(Ordering::Acquire),
                1,
                "request {i} must complete exactly once"
            );
        }
        assert_eq!(machine.exit_counters().queue_notify_exits, 0);
        assert_eq!(machine.pause(), Err(Error::MachineEnded));
        assert_eq!(machine.save_state(), Err(Error::NotPaused));
        assert_eq!(machine.save_ram(&mut io::sink()), Err(Error::NotPaused));

        // 5. Separately: pause then `stop`, and pause then `drop`, both return promptly.
        const SPIN_BSP_COUNTER: u64 = 0x20_5000;
        let spin_elf = build_two_vcpu_spinner_elf(SPIN_BSP_COUNTER, AP_CODE_ADDR);

        {
            let mut m = X86_64Machine::start(
                MachineConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    vcpus: 2,
                    initrd: None,
                    extra_cmdline: String::new(),
                    console: ConsoleConfig {
                        output_capacity: 4096,
                        input_capacity: 4096,
                        input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                    },
                    root_disk: None,
                    output_capacity: 0,
                    agent_channel: None,
                    extra: Default::default(),
                },
                &mut Cursor::new(spin_elf.clone()),
            )
            .expect("start spinner for pause+stop");
            let d = Instant::now() + FAULT_DEADLINE;
            while read_guest_u64(&m, SPIN_BSP_COUNTER) == 0
                || read_guest_u64(&m, AP_COUNTER_ADDR) == 0
            {
                assert!(Instant::now() < d, "spinner counters did not advance");
                thread::sleep(Duration::from_millis(1));
            }
            m.pause().expect("pause spinner before stop");
            assert!(m.is_paused());
            let t0 = Instant::now();
            assert_eq!(m.stop(), MachineExit::Stopped);
            assert!(
                t0.elapsed() < FAULT_DEADLINE,
                "stop while paused took {:?}",
                t0.elapsed()
            );
        }

        {
            let mut m = X86_64Machine::start(
                MachineConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    vcpus: 2,
                    initrd: None,
                    extra_cmdline: String::new(),
                    console: ConsoleConfig {
                        output_capacity: 4096,
                        input_capacity: 4096,
                        input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                    },
                    root_disk: None,
                    output_capacity: 0,
                    agent_channel: None,
                    extra: Default::default(),
                },
                &mut Cursor::new(spin_elf),
            )
            .expect("start spinner for pause+drop");
            let d = Instant::now() + FAULT_DEADLINE;
            while read_guest_u64(&m, SPIN_BSP_COUNTER) == 0
                || read_guest_u64(&m, AP_COUNTER_ADDR) == 0
            {
                assert!(Instant::now() < d, "spinner counters did not advance");
                thread::sleep(Duration::from_millis(1));
            }
            m.pause().expect("pause spinner before drop");
            assert!(m.is_paused());
            let t0 = Instant::now();
            drop(m);
            assert!(
                t0.elapsed() < FAULT_DEADLINE,
                "drop while paused took {:?}",
                t0.elapsed()
            );
        }
    }

    struct ConsoleRxGuest {
        elf: Vec<u8>,
        vq_used_addr: u64,
        irq_count_addr: u64,
        rx_buf_base: u64,
    }

    const CONSOLE_RX_SENTINEL: u8 = 0xa5;

    fn build_console_rx_guest_elf(
        console_base: u64,
        console_irq_line: u32,
        expected_irqs: u8,
    ) -> ConsoleRxGuest {
        let ioapic_base = u64::from(IOAPIC_ADDR);
        let lapic_base = u64::from(LAPIC_ADDR);

        const Q_SIZE: u16 = 8;
        const RX_BUFS: usize = 4;
        const RX_BUF_LEN: u32 = 64;
        const IRQ_VECTOR: u8 = 0x40;

        const SEG_BASE: u64 = 0x20_0000;
        const SEG_LEN: usize = 0x0c000;
        const CODE_OFF: usize = 0x0000;
        const ISR_OFF: usize = 0x1000;
        const PML4_OFF: usize = 0x2000;
        const PDPT_OFF: usize = 0x3000;
        const PD0_OFF: usize = 0x4000;
        const PD3_OFF: usize = 0x5000;
        const IDT_OFF: usize = 0x6000;
        const DATA_OFF: usize = 0x7000;
        const VQ_DESC_OFF: usize = 0x8000;
        const VQ_AVAIL_OFF: usize = 0x9000;
        const VQ_USED_OFF: usize = 0xa000;
        const RX_BUF_OFF: usize = 0xb000;

        const CODE_ADDR: u64 = SEG_BASE + CODE_OFF as u64;
        const ISR_ADDR: u64 = SEG_BASE + ISR_OFF as u64;
        const PML4_ADDR: u64 = SEG_BASE + PML4_OFF as u64;
        const IDT_ADDR: u64 = SEG_BASE + IDT_OFF as u64;
        const IDTR_ADDR: u64 = SEG_BASE + DATA_OFF as u64;
        const IRQ_COUNT_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x10;
        const LAST_USED_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x18;
        const VQ_DESC_ADDR: u64 = SEG_BASE + VQ_DESC_OFF as u64;
        const VQ_AVAIL_ADDR: u64 = SEG_BASE + VQ_AVAIL_OFF as u64;
        const VQ_USED_ADDR: u64 = SEG_BASE + VQ_USED_OFF as u64;
        const RX_BUF_BASE: u64 = SEG_BASE + RX_BUF_OFF as u64;

        let mut seg = vec![0u8; SEG_LEN];
        init_identity_page_tables(&mut seg, PML4_OFF, PDPT_OFF, PD0_OFF, PD3_OFF, SEG_BASE);
        install_idt_gate(&mut seg, IDT_OFF, DATA_OFF, IDT_ADDR, IRQ_VECTOR, ISR_ADDR);

        for i in 0..RX_BUFS {
            let buf_off = RX_BUF_OFF + i * (RX_BUF_LEN as usize);
            seg[buf_off..buf_off + (RX_BUF_LEN as usize)].fill(CONSOLE_RX_SENTINEL);
            write_vq_desc(
                &mut seg,
                VQ_DESC_OFF,
                i,
                RX_BUF_BASE + (i as u64) * u64::from(RX_BUF_LEN),
                RX_BUF_LEN,
                VIRTQ_DESC_F_WRITE,
                0,
            );
            let avail_slot_off = VQ_AVAIL_OFF + 4 + i * 2;
            seg[avail_slot_off..avail_slot_off + 2].copy_from_slice(&(i as u16).to_le_bytes());
        }
        seg[VQ_AVAIL_OFF + 2..VQ_AVAIL_OFF + 4].copy_from_slice(&(RX_BUFS as u16).to_le_bytes());

        // Interrupt handler: require InterruptStatus == INTERRUPT_VRING, write InterruptACK,
        // require InterruptStatus == 0, emit "B:<bytes>\n" from newly used RX buffers, EOI.
        let mut isr = Asm64::new();
        isr.push(&[0x50, 0x53, 0x51, 0x52, 0x56, 0x57]); // push rax,rbx,rcx,rdx,rsi,rdi
        isr.mov_rcx_imm64(console_base);
        isr.mov_eax_m32_rcx_disp(REG_INTERRUPT_STATUS as u32);
        isr.cmp_eax_imm32(INTERRUPT_VRING);
        let jne_bad_before = isr.jne_placeholder();
        isr.mov_m32_rcx_disp_eax(REG_INTERRUPT_ACK as u32);
        isr.mov_eax_m32_rcx_disp(REG_INTERRUPT_STATUS as u32);
        isr.cmp_eax_imm32(0);
        let jne_bad_after = isr.jne_placeholder();

        isr.mov_rcx_imm64(VQ_USED_ADDR + 2);
        isr.mov_ax_m16_rcx();
        isr.mov_rdx_imm64(LAST_USED_ADDR);
        isr.mov_bx_m16_rdx();
        isr.cmp_ax_bx();
        let je_bad_used = isr.je_placeholder();
        isr.mov_rdi_rax();

        isr.emit_serial_byte(b'B');
        isr.emit_serial_byte(b':');

        let used_loop = isr.pos();
        isr.cmp_bx_di();
        let je_used_done = isr.je_placeholder();
        isr.movzx_rax_bx();
        isr.and_eax_imm8((Q_SIZE - 1) as u8);
        isr.shl_rax_imm8(3);
        isr.mov_rcx_imm64(VQ_USED_ADDR + 4);
        isr.add_rcx_rax();
        isr.mov_eax_m32_rcx_disp(0);
        isr.shl_rax_imm8(6);
        isr.mov_rsi_imm64(RX_BUF_BASE);
        isr.add_rsi_rax();
        isr.mov_eax_m32_rcx_disp(4);
        isr.mov_rcx_rax();
        isr.test_rcx_rcx();
        let je_bad_used_len = isr.je_placeholder();
        isr.mov_dx_imm16(0x3f8);
        let byte_loop = isr.pos();
        isr.mov_al_m8_rsi();
        isr.out_dx_al();
        isr.inc_rsi();
        isr.dec_rcx();
        isr.jne_back(byte_loop);
        isr.inc_bx();
        isr.jmp_back(used_loop);

        let used_done = isr.pos();
        isr.patch(je_used_done, used_done);
        isr.mov_rdx_imm64(LAST_USED_ADDR);
        isr.mov_ax_bx();
        isr.mov_m16_rdx_ax();
        // The count is in memory before the newline the host waits for.
        isr.mov_rdx_imm64(IRQ_COUNT_ADDR);
        isr.inc_m64_rdx();
        isr.emit_serial_byte(b'\n');
        let jmp_eoi_ok = isr.jmp_placeholder();

        let bad_before = isr.pos();
        isr.patch(jne_bad_before, bad_before);
        isr.emit_serial_byte(b'!');
        isr.emit_serial_byte(b'1');
        isr.emit_serial_byte(b'\n');
        isr.mov_rdx_imm64(IRQ_COUNT_ADDR);
        isr.mov_m64_rdx_imm32(u32::from(expected_irqs));
        let jmp_eoi_b1 = isr.jmp_placeholder();

        let bad_after = isr.pos();
        isr.patch(jne_bad_after, bad_after);
        isr.emit_serial_byte(b'!');
        isr.emit_serial_byte(b'2');
        isr.emit_serial_byte(b'\n');
        isr.mov_rdx_imm64(IRQ_COUNT_ADDR);
        isr.mov_m64_rdx_imm32(u32::from(expected_irqs));
        let jmp_eoi_b2 = isr.jmp_placeholder();

        let bad_used = isr.pos();
        isr.patch(je_bad_used, bad_used);
        isr.patch(je_bad_used_len, bad_used);
        isr.emit_serial_byte(b'!');
        isr.emit_serial_byte(b'3');
        isr.emit_serial_byte(b'\n');
        isr.mov_rdx_imm64(IRQ_COUNT_ADDR);
        isr.mov_m64_rdx_imm32(u32::from(expected_irqs));

        let eoi_pos = isr.pos();
        isr.patch(jmp_eoi_ok, eoi_pos);
        isr.patch(jmp_eoi_b1, eoi_pos);
        isr.patch(jmp_eoi_b2, eoi_pos);
        isr.mov_rax_imm64(lapic_base);
        isr.mov_m32_rax_disp_imm32(0xb0, 0);
        isr.push(&[0x5f, 0x5e, 0x5a, 0x59, 0x5b, 0x58, 0x48, 0xcf]); // pop rdi..rax; iretq
        assert!(isr.0.len() <= 0x1000);
        seg[ISR_OFF..ISR_OFF + isr.0.len()].copy_from_slice(&isr.0);

        // Main guest code: route console IRQ, bring up virtio console RX queue, notify via
        // ioeventfd, report "R\n" on 8250, halt with interrupts enabled until `expected_irqs`
        // interrupts have run, then reset.
        let mut code = Asm64::new();
        code.emit_apic_and_ioapic_setup(
            PML4_ADDR,
            IDTR_ADDR,
            lapic_base,
            ioapic_base,
            console_irq_line,
            IRQ_VECTOR,
        );
        code.emit_virtio_blk_bringup(
            console_base,
            u32::from(Q_SIZE),
            VQ_DESC_ADDR,
            VQ_AVAIL_ADDR,
            VQ_USED_ADDR,
        );
        code.mov_m32_rax_disp_imm32(REG_QUEUE_NOTIFY as u32, 0);
        code.emit_serial_byte(b'R');
        code.emit_serial_byte(b'\n');

        code.mov_rdx_imm64(IRQ_COUNT_ADDR);
        let wait_loop = code.pos();
        code.push(&[0xfa]); // cli
        code.cmp_m64_rdx_imm8(expected_irqs);
        let jae_done = code.jae_placeholder();
        code.push(&[0xfb, 0xf4]); // sti; hlt
        code.jmp_back(wait_loop);
        let done_pos = code.pos();
        code.patch(jae_done, done_pos);
        code.push(&[0xfa]); // cli
        code.emit_kbd_reset();
        assert!(code.0.len() <= 0x1000);
        seg[CODE_OFF..CODE_OFF + code.0.len()].copy_from_slice(&code.0);

        let elf = build_elf64(
            CODE_ADDR,
            &[ElfPhdrSpec {
                p_offset: 0x200,
                p_paddr: SEG_BASE,
                p_filesz: seg.len() as u64,
                p_memsz: seg.len() as u64,
            }],
            &[(0x200, &seg)],
        );

        ConsoleRxGuest {
            elf,
            vq_used_addr: VQ_USED_ADDR,
            irq_count_addr: IRQ_COUNT_ADDR,
            rx_buf_base: RX_BUF_BASE,
        }
    }

    pub(super) fn run_console_input_reaches_guest_and_interrupt_ack_clears_status() {
        let Some(console_irq_line) = query_irq_line(0) else {
            return;
        };
        let console_base = virtio_mmio_addr(0)
            .expect("virtio-mmio address for console slot 0")
            .raw();
        let guest = build_console_rx_guest_elf(console_base, console_irq_line, 2);

        let deadline = Instant::now() + FAULT_DEADLINE;
        let mut machine = X86_64Machine::start(
            MachineConfig {
                ram_bytes: MIN_RAM_BYTES,
                vcpus: 1,
                initrd: None,
                extra_cmdline: String::new(),
                console: ConsoleConfig {
                    output_capacity: 4096,
                    input_capacity: 64,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: None,
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut Cursor::new(guest.elf),
        )
        .expect("start console-input guest");

        assert!(
            machine.wait_serial(b"R\n", deadline),
            "guest did not report console ready on 8250 (serial={:?})",
            String::from_utf8_lossy(&machine.serial_output().snapshot())
        );

        assert_eq!(machine.write_console_input(b"first-batch"), 11);
        assert!(
            machine.wait_serial(b"B:first-batch\n", deadline),
            "guest did not report first console input batch on 8250 (serial={:?})",
            String::from_utf8_lossy(&machine.serial_output().snapshot())
        );

        assert_eq!(machine.write_console_input(b"second-batch"), 12);
        assert!(
            machine.wait_serial(b"B:second-batch\n", deadline),
            "guest did not report second console input batch on 8250 (serial={:?})",
            String::from_utf8_lossy(&machine.serial_output().snapshot())
        );

        let exit = machine.wait_exit(deadline);
        let serial_snap = machine.serial_output().snapshot();
        assert_eq!(
            exit,
            Some(MachineExit::Reset),
            "guest must end with MachineExit::Reset (serial={:?})",
            String::from_utf8_lossy(&serial_snap)
        );
        assert_eq!(
            serial_snap.as_slice(),
            b"R\nB:first-batch\nB:second-batch\n",
            "unexpected 8250 output from console-input guest"
        );
        assert_eq!(read_guest_u64(&machine, guest.irq_count_addr), 2);
        let counters = machine.exit_counters();
        assert_eq!(
            counters.queue_notify_exits, 0,
            "console input delivery must not add QueueNotify exits (counters={counters:?})"
        );
        assert!(
            counters.mmio_exits > 0,
            "console setup and InterruptACK must produce MMIO exits (counters={counters:?})"
        );
        assert_eq!(machine.write_console_input(b"after-end"), 0);
    }

    pub(super) fn run_console_input_waits_while_paused_and_delivers_on_resume() {
        let Some(console_irq_line) = query_irq_line(0) else {
            return;
        };
        let console_base = virtio_mmio_addr(0)
            .expect("virtio-mmio address for console slot 0")
            .raw();
        let guest = build_console_rx_guest_elf(console_base, console_irq_line, 2);

        const IN_CAP: usize = 16;
        let deadline = Instant::now() + FAULT_DEADLINE;
        let mut machine = X86_64Machine::start(
            MachineConfig {
                ram_bytes: MIN_RAM_BYTES,
                vcpus: 1,
                initrd: None,
                extra_cmdline: String::new(),
                console: ConsoleConfig {
                    output_capacity: 4096,
                    input_capacity: IN_CAP,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: None,
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut Cursor::new(guest.elf),
        )
        .expect("start paused console-input guest");

        assert!(
            machine.wait_serial(b"R\n", deadline),
            "guest did not report console ready on 8250 (serial={:?})",
            String::from_utf8_lossy(&machine.serial_output().snapshot())
        );

        assert_eq!(machine.write_console_input(b"pre-pause"), 9);
        assert!(
            machine.wait_serial(b"B:pre-pause\n", deadline),
            "guest did not report pre-pause batch (serial={:?})",
            String::from_utf8_lossy(&machine.serial_output().snapshot())
        );

        machine.pause().expect("pause console-input guest");
        assert!(machine.is_paused());

        let paused_used = read_guest_u16(&machine, guest.vq_used_addr + 2);
        let paused_irqs = read_guest_u64(&machine, guest.irq_count_addr);
        let paused_serial_written = machine.serial_output().total_written();
        let paused_exits = machine.exit_counters();
        assert_eq!(paused_used, 1);
        assert_eq!(paused_irqs, 1);

        // Write past the 16-byte input ring while paused: short count, non-blocking, bounded.
        assert_eq!(machine.write_console_input(b"0123456789abcdefXXXX"), IN_CAP);
        assert_eq!(machine.write_console_input(b"more"), 0);

        let rx_buf1 = guest.rx_buf_base + 64;
        for sample in 0..4 {
            if sample > 0 {
                thread::sleep(Duration::from_millis(50));
            }
            assert_eq!(
                read_guest_u16(&machine, guest.vq_used_addr + 2),
                paused_used,
                "RX used.idx moved while paused (sample {sample})"
            );
            assert_eq!(
                read_guest_u64(&machine, guest.irq_count_addr),
                paused_irqs,
                "IRQ count moved while paused (sample {sample})"
            );
            assert_eq!(
                machine.serial_output().total_written(),
                paused_serial_written,
                "serial output moved while paused (sample {sample})"
            );
            assert_eq!(
                machine.exit_counters(),
                paused_exits,
                "exit counters moved while paused (sample {sample})"
            );
            let mut probe = [0u8; IN_CAP];
            machine
                .read_guest_memory(GuestAddress(rx_buf1), &mut probe)
                .expect("read paused RX buffer");
            assert_eq!(
                probe, [CONSOLE_RX_SENTINEL; IN_CAP],
                "RX guest buffer changed while paused (sample {sample})"
            );
        }

        // Resume with no further host write: the 16 accepted bytes must arrive in order.
        machine.resume();
        let resume_deadline = Instant::now() + FAULT_DEADLINE;
        assert!(
            machine.wait_serial(b"B:0123456789abcdef\n", resume_deadline),
            "bytes written while paused did not arrive after resume (serial={:?})",
            String::from_utf8_lossy(&machine.serial_output().snapshot())
        );

        let exit = machine.wait_exit(resume_deadline);
        let serial_snap = machine.serial_output().snapshot();
        assert_eq!(
            exit,
            Some(MachineExit::Reset),
            "guest must end with MachineExit::Reset (serial={:?})",
            String::from_utf8_lossy(&serial_snap)
        );
        assert_eq!(
            serial_snap.as_slice(),
            b"R\nB:pre-pause\nB:0123456789abcdef\n"
        );
        assert_eq!(read_guest_u64(&machine, guest.irq_count_addr), 2);
        assert_eq!(machine.exit_counters().queue_notify_exits, 0);
        assert_eq!(machine.write_console_input(b"ended"), 0);
    }

    fn write_all_console_input(machine: &X86_64Machine, bytes: &[u8], deadline: Instant) {
        let mut sent = 0usize;
        while sent < bytes.len() {
            let n = machine.write_console_input(&bytes[sent..]);
            if n > 0 {
                sent += n;
            } else {
                assert!(
                    Instant::now() < deadline,
                    "timed out queuing console input after {sent}/{} bytes",
                    bytes.len()
                );
                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    fn wait_console_after(
        machine: &X86_64Machine,
        marker: &[u8],
        needle: &[u8],
        deadline: Instant,
    ) -> bool {
        let out = machine.console_output();
        loop {
            let snap = out.snapshot();
            if let Some(pos) = snap.windows(marker.len()).position(|w| w == marker) {
                let tail = &snap[pos + marker.len()..];
                if tail.windows(needle.len()).any(|w| w == needle) {
                    return true;
                }
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn guest_failure(mut machine: X86_64Machine, what: &str) -> ! {
        let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
        let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
        let exit = machine.stop();
        panic!("{what} (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}");
    }

    /// Boots the Linux fixture on `rootfs_file` with a shell on `hvc0`, types `script`, waits
    /// for `done` in the shell's output, reboots, and returns everything the console printed.
    fn run_guest_script(
        vmlinux_path: &Path,
        rootfs_file: File,
        extra_cmdline: &str,
        script: &str,
        done: &[u8],
    ) -> String {
        let extra = ExtraDevices::default();
        run_guest_script_with(
            vmlinux_path,
            rootfs_file,
            extra,
            extra_cmdline,
            script,
            done,
        )
    }

    fn file_disk(file: File, read_only: bool) -> Block<Box<dyn BlockBackend>> {
        let backend = FileBlockBackend::new(file).expect("FileBlockBackend::new");
        Block::new(Box::new(backend) as Box<dyn BlockBackend>, read_only, 256).expect("Block::new")
    }

    /// Creates `path` as a zero-filled disk of `sectors` sectors with `line` at each of
    /// `marked` sectors, for a guest to read back.
    fn create_marked_disk(path: &Path, sectors: u64, marked: &[(u64, &str)]) {
        let file = File::create_new(path).expect("create disk file");
        file.set_len(sectors * 512).expect("size disk file");
        for &(sector, line) in marked {
            file.write_all_at(line.as_bytes(), sector * 512)
                .expect("write disk marker");
        }
    }

    fn open_disk(path: &Path, writable: bool) -> File {
        OpenOptions::new()
            .read(true)
            .write(writable)
            .open(path)
            .expect("open disk file")
    }

    /// The text at the start of `sector`, up to its first NUL.
    fn disk_line(path: &Path, sector: u64) -> String {
        let mut buf = [0u8; 512];
        open_disk(path, false)
            .read_exact_at(&mut buf, sector * 512)
            .expect("read disk sector");
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..end]).into_owned()
    }

    /// As [`run_guest_script`], with `extra` attached after the root disk.
    fn run_guest_script_with(
        vmlinux_path: &Path,
        rootfs_file: File,
        extra: ExtraDevices,
        extra_cmdline: &str,
        script: &str,
        done: &[u8],
    ) -> String {
        let then = |_: &X86_64Machine| {};
        run_guest_script_then(
            vmlinux_path,
            rootfs_file,
            extra,
            extra_cmdline,
            script,
            done,
            then,
        )
    }

    /// As [`run_guest_script_with`], calling `then` on the machine between the script's end
    /// and the reboot.
    fn run_guest_script_then(
        vmlinux_path: &Path,
        rootfs_file: File,
        extra: ExtraDevices,
        extra_cmdline: &str,
        script: &str,
        done: &[u8],
        then: impl FnOnce(&X86_64Machine),
    ) -> String {
        let block = file_disk(rootfs_file, false);
        let mut kernel = File::open(vmlinux_path).expect("open vmlinux");

        let t0 = Instant::now();
        let mut machine = X86_64Machine::start(
            MachineConfig {
                ram_bytes: GUEST_RAM_BYTES,
                vcpus: 1,
                initrd: None,
                extra_cmdline: format!("init=/sbin/vivid-init {extra_cmdline}"),
                console: ConsoleConfig {
                    output_capacity: 64 * 1024,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(block),
                output_capacity: 0,
                agent_channel: None,
                extra,
            },
            &mut kernel,
        )
        .expect("X86_64Machine::start (guest script)");

        if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + BOOT_DEADLINE) {
            guest_failure(machine, "guest did not print VIVID-FIXTURE-READY");
        }
        let deadline = Instant::now() + BOOT_DEADLINE;
        if !wait_console_after(&machine, b"VIVID-FIXTURE-READY", b"# ", deadline) {
            guest_failure(machine, "guest shell prompt did not appear");
        }
        write_all_console_input(&machine, script.as_bytes(), deadline);
        if !machine.wait_console(done, deadline) {
            guest_failure(machine, "guest script did not finish");
        }
        then(&machine);
        let reset_deadline = Instant::now() + RESET_DEADLINE;
        write_all_console_input(&machine, b"reboot -f\n", reset_deadline);
        if machine.wait_exit(reset_deadline) != Some(MachineExit::Reset) {
            guest_failure(machine, "reboot -f did not reset the machine");
        }
        let text = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
        machine.stop();
        text
    }

    /// The read-only-compatible feature word of an ext4 image's superblock.
    fn ext4_ro_compat_features(image: &File) -> u32 {
        let mut word = [0u8; 4];
        image
            .read_exact_at(&mut word, 1024 + 0x64)
            .expect("read the feature word");
        u32::from_le_bytes(word)
    }

    pub(super) fn run_linux_root_is_writable_on_plain_and_quota_images() {
        const EXT4_RO_COMPAT_QUOTA: u32 = 0x0100;
        const EXT4_RO_COMPAT_PROJECT: u32 = 0x2000;
        // The shell echoes what is typed; the quotes keep the end marker out of that echo.
        const SCRIPT: &str = "while read d m f o r; do [ \"$m\" = / ] && echo \"WP-MOUNT=$o\"; \
            done < /proc/mounts; echo wp-data-$((6*7)) | dd of=/wprobe conv=fsync 2>/dev/null; \
            echo \"WP-DD=$?\"; echo \"WP-READ=$(cat /wprobe)\"; echo WP\"\"-DONE\n";

        if !kvm_available() {
            return;
        }
        let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
            return;
        };

        let quota_path = rootfs_path.with_file_name("rootfs-quota.ext4");
        assert!(
            quota_path.is_file(),
            "missing {}: rebuild with `cargo xtask fixtures --vivid`",
            quota_path.display()
        );

        let check = |what: &str, text: &str| {
            for needle in ["WP-MOUNT=rw", "WP-DD=0", "WP-READ=wp-data-42"] {
                assert!(
                    text.contains(needle),
                    "{what}: the guest did not print {needle}\n--- hvc0 ---\n{text}"
                );
            }
        };

        let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "writable-plain");
        let text = run_guest_script(&vmlinux_path, rootfs_file, "", SCRIPT, b"WP-DONE");
        check("plain image", &text);

        let (_tmp, rootfs_file) = copy_rootfs(&quota_path, "writable-quota");
        let features = ext4_ro_compat_features(&rootfs_file);
        assert_eq!(
            features & (EXT4_RO_COMPAT_QUOTA | EXT4_RO_COMPAT_PROJECT),
            EXT4_RO_COMPAT_QUOTA | EXT4_RO_COMPAT_PROJECT,
            "the image does not have the quota and project features ({features:#x})"
        );
        let text = run_guest_script(&vmlinux_path, rootfs_file, "", SCRIPT, b"WP-DONE");
        check("image with the quota and project features", &text);
    }

    pub(super) fn run_linux_guest_honours_file_capabilities_and_acls_on_ext4() {
        if !kvm_available() {
            return;
        }
        let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
            return;
        };
        let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "ext4-attributes");
        let script = format!(
            "echo 'u:x:{ACL_USER_ID}:{ACL_USER_ID}::/:/bin/sh' >> /etc/passwd; \
                echo 'while read k v; do [ \"$k\" = CapEff: ] && echo $v; done < /proc/self/status' \
                > /probe.sh; \
                echo \"XA-PLAIN=$(/bin/busybox su u -c '/bin/sh /probe.sh' 2>&1)\"; \
                echo \"XA-CAP=$(/bin/busybox su u -c '/cap/sh /probe.sh' 2>&1)\"; \
                echo \"XA-MODE=$(/bin/busybox su u -c 'cat /mode-file' 2>&1)\"; \
                echo \"XA-ACL=$(/bin/busybox su u -c 'cat /acl-file' 2>&1)\"; \
                echo \"XA-ROOT=$(cat /mode-file)\"; \
                echo \"XA-STAT=$(stat -c '%a %u %g' /acl-file)\"; \
                echo \"XA-ID=$(/bin/busybox su u -c 'id -u' 2>&1):$(/bin/busybox su u -c 'id -G' 2>&1):\"; \
                echo XA\"\"-DONE\n"
        );
        let text = run_guest_script(&vmlinux_path, rootfs_file, "", &script, b"XA-DONE");
        for needle in [
            // The user has no capability of its own, and gets the file's from `/cap/sh`.
            String::from("XA-PLAIN=0000000000000000"),
            format!("XA-CAP={CAP_NET_RAW:016x}"),
            // The mode keeps the user out, and the ACL lets it in.
            String::from("XA-MODE=cat: can't open '/mode-file': Permission denied"),
            // By its mode and owner `/acl-file` is root's alone, as `/mode-file` is, and the user
            // is in no group but its own.
            String::from("XA-STAT=640 0 0"),
            format!("XA-ID={ACL_USER_ID}:{ACL_USER_ID}:"),
            format!("XA-ACL={ROOT_FILE_LINE}"),
            format!("XA-ROOT={ROOT_FILE_LINE}"),
        ] {
            assert!(
                text.contains(&needle),
                "the guest did not print {needle}\n--- hvc0 ---\n{text}"
            );
        }
    }

    pub(super) fn run_linux_guest_has_overlayfs_and_erofs() {
        // An overlay of a tmpfs upper over a directory of the root: a file is read through it,
        // a write to it lands in the upper, and the lower keeps its last line. EROFS has no
        // image here to mount, so the check is that the guest kernel registered it.
        const SCRIPT: &str = "mkdir /tmp/u /tmp/w /tmp/m; \
            mount -t overlay overlay -o lowerdir=/sbin,upperdir=/tmp/u,workdir=/tmp/w /tmp/m; \
            echo \"OV-MNT=$?\"; echo \"OV-LOWER=$(head -n 1 /tmp/m/vivid-init)\"; \
            echo ov-data-$((6*7)) >> /tmp/m/vivid-init; \
            echo \"OV-UPPER=$(tail -n 1 /tmp/u/vivid-init)\"; \
            echo \"OV-ROOT=$(tail -n 1 /sbin/vivid-init)\"; \
            while read a b; do [ \"$a\" = erofs ] && echo \"FS-BLOCK=$a\"; done < /proc/filesystems; \
            echo OV\"\"-DONE\n";

        if !kvm_available() {
            return;
        }
        let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
            return;
        };

        let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "overlay");
        let text = run_guest_script(&vmlinux_path, rootfs_file, "", SCRIPT, b"OV-DONE");
        // `#!/bin/sh` and `exec /bin/sh` are the first and last lines of the fixture's init
        // script, the file the guest reads through the overlay: a change to that script moves them.
        for needle in [
            "OV-MNT=0",
            "OV-LOWER=#!/bin/sh",
            "OV-UPPER=ov-data-42",
            "OV-ROOT=exec /bin/sh",
            "FS-BLOCK=erofs",
        ] {
            assert!(
                text.contains(needle),
                "the guest did not print {needle}\n--- hvc0 ---\n{text}"
            );
        }
    }

    pub(super) fn run_linux_guest_reads_and_writes_extra_disks_by_name() {
        // Four extra disks make six devices, every virtio interrupt line the x86-64 machine
        // has. Each disk has its own size and its own line at sector 7, so what the guest
        // reads under a name says which backend the name got; the first is read-only.
        const SCRIPT: &str = "for d in vdb vdc vdd vde; do \
            echo \"XD-$d: size=$(cat /sys/block/$d/size) ro=$(cat /sys/block/$d/ro) \
            host=$(dd if=/dev/$d bs=512 skip=7 count=1 2>/dev/null | head -n 1)\"; \
            echo guest-$d-$((6*7)) | dd of=/dev/$d bs=512 seek=3 2>/dev/null; \
            echo \"XD-$d: write=$?\"; done; sync; echo XD\"\"-DONE\n";

        if !kvm_available() {
            return;
        }
        let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
            return;
        };

        let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "extra-disks");
        let paths: Vec<PathBuf> = (0..4)
            .map(|i| tmp.path().join(format!("extra-{i}.img")))
            .collect();
        let mut disks = Vec::new();
        for (i, path) in (0u64..).zip(&paths) {
            create_marked_disk(path, (i + 1) * 2048, &[(7, &format!("host-disk-{i}\n"))]);
            disks.push(file_disk(open_disk(path, i != 0), i == 0));
        }

        let extra = ExtraDevices {
            disks,
            ..Default::default()
        };
        let text = run_guest_script_with(&vmlinux_path, rootfs_file, extra, "", SCRIPT, b"XD-DONE");
        for needle in [
            "XD-vdb: size=2048 ro=1 host=host-disk-0",
            "XD-vdc: size=4096 ro=0 host=host-disk-1",
            "XD-vdd: size=6144 ro=0 host=host-disk-2",
            "XD-vde: size=8192 ro=0 host=host-disk-3",
            "XD-vdb: write=1",
            "XD-vdc: write=0",
            "XD-vdd: write=0",
            "XD-vde: write=0",
        ] {
            assert!(
                text.contains(needle),
                "the guest did not print {needle}\n--- hvc0 ---\n{text}"
            );
        }
        assert_eq!(disk_line(&paths[0], 3), "");
        assert_eq!(disk_line(&paths[1], 3), "guest-vdc-42\n");
        assert_eq!(disk_line(&paths[2], 3), "guest-vdd-42\n");
        assert_eq!(disk_line(&paths[3], 3), "guest-vde-42\n");

        // A seventh device has no interrupt line, and the machine says so instead of starting.
        let (over_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "extra-disks-over");
        let mut disks = Vec::new();
        for i in 0..5 {
            let path = over_tmp.path().join(format!("extra-{i}.img"));
            create_marked_disk(&path, 8, &[]);
            disks.push(file_disk(open_disk(&path, true), false));
        }
        let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
        let refused = X86_64Machine::start(
            MachineConfig {
                ram_bytes: GUEST_RAM_BYTES,
                vcpus: 1,
                initrd: None,
                extra_cmdline: String::from("init=/sbin/vivid-init"),
                console: ConsoleConfig {
                    output_capacity: 64 * 1024,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(file_disk(rootfs_file, false)),
                output_capacity: 0,
                agent_channel: None,
                extra: ExtraDevices {
                    disks,
                    ..Default::default()
                },
            },
            &mut kernel,
        );
        match refused {
            Err(err) => assert_eq!(err, Error::Device("no IRQ line available for extra disk")),
            Ok(_) => panic!("a machine with seven devices started"),
        }
    }

    pub(super) fn run_linux_overlay_of_a_lower_disk_and_an_upper_disk() {
        // The shape of a root made of two devices: a read-only lower on `vdb` and a writable
        // upper on `vdc`, both copies of the fixture's ext4 image here. A file is read through
        // the overlay from the lower, a write to it lands on the upper disk, and the lower disk
        // is not written.
        const SCRIPT: &str = "mkdir /tmp/lo /tmp/up /tmp/m; \
            mount -t ext4 -o ro /dev/vdb /tmp/lo; echo \"OD-LO=$?\"; \
            mount -t ext4 /dev/vdc /tmp/up; echo \"OD-UP=$?\"; mkdir /tmp/up/u /tmp/up/w; \
            mount -t overlay overlay \
            -o lowerdir=/tmp/lo/sbin,upperdir=/tmp/up/u,workdir=/tmp/up/w /tmp/m; \
            echo \"OD-MNT=$?\"; echo \"OD-READ=$(head -n 1 /tmp/m/vivid-init)\"; \
            echo od-data-$((6*7)) >> /tmp/m/vivid-init; \
            echo \"OD-UPPER=$(tail -n 1 /tmp/up/u/vivid-init)\"; \
            echo \"OD-LOWER=$(tail -n 1 /tmp/lo/sbin/vivid-init)\"; \
            umount /tmp/m; umount /tmp/up; echo \"OD-UMNT=$?\"; echo OD\"\"-DONE\n";

        if !kvm_available() {
            return;
        }
        let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
            return;
        };

        let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "overlay-disks");
        let lower_path = tmp.path().join("lower.ext4");
        let upper_path = tmp.path().join("upper.ext4");
        fs::copy(&rootfs_path, &lower_path).expect("copy the lower image");
        fs::copy(&rootfs_path, &upper_path).expect("copy the upper image");
        let disks = vec![
            file_disk(open_disk(&lower_path, false), true),
            file_disk(open_disk(&upper_path, true), false),
        ];

        let extra = ExtraDevices {
            disks,
            ..Default::default()
        };
        let text = run_guest_script_with(&vmlinux_path, rootfs_file, extra, "", SCRIPT, b"OD-DONE");
        // `#!/bin/sh` and `exec /bin/sh` are the first and last lines of the fixture's init
        // script, the file the guest reads through the overlay: a change to that script moves them.
        for needle in [
            "OD-LO=0",
            "OD-UP=0",
            "OD-MNT=0",
            "OD-READ=#!/bin/sh",
            "OD-UPPER=od-data-42",
            "OD-LOWER=exec /bin/sh",
            "OD-UMNT=0",
        ] {
            assert!(
                text.contains(needle),
                "the guest did not print {needle}\n--- hvc0 ---\n{text}"
            );
        }
        let fixture = fs::read(&rootfs_path).expect("read the fixture image");
        assert!(
            fs::read(&lower_path).expect("read the lower image") == fixture,
            "the read-only lower disk was written"
        );
        let upper = fs::read(&upper_path).expect("read the upper image");
        let written = b"od-data-42\n";
        assert!(
            upper.windows(written.len()).any(|w| w == written),
            "the line written through the overlay is not on the upper disk"
        );
    }

    pub(super) fn run_linux_guest_maps_a_file_as_persistent_memory() {
        // The mapped file is a copy of the fixture's ext4 image, mounted with `dax`. A program
        // run from the mount is mapped straight from the device, a file written through the
        // mount and synced (a flush request to the device) reads back, and the host's file is
        // unchanged afterwards: the mapping is private. An extra disk sits in the slot before
        // the mapped file and still answers. A second, small mapped file is `/dev/pmem1`; the
        // guest overwrites its first line and the host's file keeps its own.
        const SCRIPT: &str = "echo \"PM-SIZE=$(cat /sys/block/pmem0/size)\"; mkdir /tmp/pm; \
            mount -t ext4 -o dax /dev/pmem0 /tmp/pm; echo \"PM-MNT=$?\"; \
            while read dev dir type opts rest; do \
            [ \"$dir\" = /tmp/pm ] && echo \"PM-OPTS=$opts\"; done < /proc/mounts; \
            echo \"PM-EXEC=$(/tmp/pm/bin/busybox echo ran-$((6*7)))\"; \
            echo pm-data-$((6*7)) > /tmp/pm/pm-file; \
            dd if=/dev/zero of=/tmp/pm/pm-synced bs=4096 count=4 conv=fsync 2>/dev/null; \
            echo \"PM-FSYNC=$?\"; \
            echo \"PM-READ=$(cat /tmp/pm/pm-file)\"; \
            echo \"PM-DISK=$(head -n 1 /dev/vdb)\"; \
            echo \"PM1-SIZE=$(cat /sys/block/pmem1/size)\"; \
            echo \"PM1-HOST=$(head -n 1 /dev/pmem1)\"; \
            echo guest-pmem1-0 > /dev/pmem1; sync; \
            echo \"PM1-GUEST=$(head -n 1 /dev/pmem1)\"; \
            umount /tmp/pm; echo \"PM-UMNT=$?\"; echo PM\"\"-DONE\n";

        if !kvm_available() {
            return;
        }
        let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
            return;
        };

        let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "mapped-file");
        let mapped_path = tmp.path().join("mapped.ext4");
        fs::copy(&rootfs_path, &mapped_path).expect("copy the mapped image");
        let image_len = fs::metadata(&mapped_path).expect("mapped image").len();
        let mapped_len = image_len.next_multiple_of(PMEM_ALIGN);
        open_disk(&mapped_path, true)
            .set_len(mapped_len)
            .expect("pad the mapped image");
        let before = fs::read(&mapped_path).expect("read the mapped image");
        let sectors = mapped_len / 512;
        let disk_path = tmp.path().join("disk.img");
        create_marked_disk(&disk_path, 2048, &[(0, "host-disk-0\n")]);
        let small_path = tmp.path().join("small.img");
        create_marked_disk(&small_path, PMEM_ALIGN / 512, &[(0, "host-pmem1-0\n")]);
        let extra = ExtraDevices {
            disks: vec![file_disk(open_disk(&disk_path, false), true)],
            mapped: vec![
                open_disk(&mapped_path, false).into(),
                open_disk(&small_path, false).into(),
            ],
            ..Default::default()
        };

        let text = run_guest_script_with(&vmlinux_path, rootfs_file, extra, "", SCRIPT, b"PM-DONE");
        for needle in [
            format!("PM-SIZE={sectors}"),
            String::from("PM-MNT=0"),
            String::from("PM-EXEC=ran-42"),
            String::from("PM-FSYNC=0"),
            String::from("PM-READ=pm-data-42"),
            String::from("PM-DISK=host-disk-0"),
            format!("PM1-SIZE={}", PMEM_ALIGN / 512),
            String::from("PM1-HOST=host-pmem1-0"),
            String::from("PM1-GUEST=guest-pmem1-0"),
            String::from("PM-UMNT=0"),
        ] {
            assert!(
                text.contains(&needle),
                "the guest did not print {needle}\n--- hvc0 ---\n{text}"
            );
        }
        let opts = text
            .lines()
            .find_map(|l| l.strip_prefix("PM-OPTS="))
            .expect("the guest printed the mount's options");
        assert!(
            opts.split(',').any(|o| o.trim().starts_with("dax")),
            "{opts}"
        );
        assert!(
            fs::read(&mapped_path).expect("read the mapped image") == before,
            "the guest's writes reached the mapped file"
        );
        assert_eq!(disk_line(&small_path, 0), "host-pmem1-0\n");
    }

    /// Whether this host lets a process watch its own memory for first touches.
    fn missing_watch_available() -> bool {
        let ram = GuestRam::reserve(PMEM_ALIGN).expect("reserve");
        match ram.watch_missing(&[(0, PMEM_ALIGN)], |_, _| Ok(())) {
            Ok(_) => true,
            Err(PlatformError::Unsupported) => {
                eprintln!("skipping Vivid lazy mapped memory test: no kernel-mode userfaultfd");
                false
            }
            Err(err) => panic!("watch_missing: {err:?}"),
        }
    }

    pub(super) fn run_linux_guest_uses_lazily_supplied_mapped_memory() {
        // The same guest work as on a mapped file, on memory that starts empty. The resolver
        // supplies 64 KiB around each first touch from the image, alternately by a copy and by
        // mapping the file, and notes what it was asked for. The image is followed by 2 MiB
        // the filesystem does not reach, with a line in its first page, which the monitor
        // reads, and one in its last page, the device's last, which the guest reads: every
        // part of the device is the resolver's to supply, whoever touches it.
        const UNIT: u64 = 64 * 1024;
        const SCRIPT: &str = "echo \"LZ-SIZE=$(cat /sys/block/pmem0/size)\"; mkdir /tmp/pm; \
            echo \"LZ-TAIL=$(dd if=/dev/pmem0 bs=4096 \
            skip=$(($(cat /sys/block/pmem0/size)/8-1)) count=1 2>/dev/null | head -n 1)\"; \
            mount -t ext4 -o dax /dev/pmem0 /tmp/pm; echo \"LZ-MNT=$?\"; \
            echo \"LZ-EXEC=$(/tmp/pm/bin/busybox echo ran-$((6*7)))\"; \
            echo lz-data-$((6*7)) > /tmp/pm/lz-file; \
            dd if=/dev/zero of=/tmp/pm/lz-synced bs=4096 count=4 conv=fsync 2>/dev/null; \
            echo \"LZ-FSYNC=$?\"; echo \"LZ-READ=$(cat /tmp/pm/lz-file)\"; \
            umount /tmp/pm; echo \"LZ-UMNT=$?\"; echo LZ\"\"-DONE\n";

        if !kvm_available() || !missing_watch_available() {
            return;
        }
        let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
            return;
        };

        let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "lazy-mapped");
        let image_path = tmp.path().join("image.ext4");
        fs::copy(&rootfs_path, &image_path).expect("copy the image");
        let len = fs::metadata(&image_path)
            .expect("image")
            .len()
            .next_multiple_of(PMEM_ALIGN)
            + PMEM_ALIGN;
        let (monitor_at, tail_at) = (len - PMEM_ALIGN, len - 4096);
        let padded = open_disk(&image_path, true);
        padded.set_len(len).expect("pad the image");
        padded
            .write_all_at(b"lz-monitor-0\n", monitor_at)
            .expect("write the monitor's line");
        padded
            .write_all_at(b"lz-tail-0\n", tail_at)
            .expect("write the last page's line");
        let before = fs::read(&image_path).expect("read the image");

        let asked = Arc::new(Mutex::new(Vec::new()));
        let image = open_disk(&image_path, false);
        let resolve = {
            let asked = Arc::clone(&asked);
            move |memory: &MappedMemory, offset: u64, fault_len: u64| {
                asked.lock().expect("asked").push((offset, fault_len));
                let unit = offset - offset % UNIT;
                if (unit / UNIT).is_multiple_of(2) {
                    let mut bytes = vec![0u8; UNIT as usize];
                    image
                        .read_exact_at(&mut bytes, unit)
                        .map_err(|_| PlatformError::InvalidArgument)?;
                    memory.fill(unit, &bytes)
                } else {
                    memory.map_piece(unit, image.as_fd(), unit, UNIT)
                }
            }
        };
        let extra = ExtraDevices {
            mapped: vec![Mapped::Lazy(LazyMapped {
                len,
                missing: None,
                prepare: None,
                resolve: Box::new(resolve),
            })],
            ..Default::default()
        };

        // A read by the monitor of a page nobody touched waits for the resolver as a vCPU does.
        let page = rvisor_kernel_platform::dirty_page_bytes();
        let monitor_reads = |machine: &X86_64Machine| {
            let asked_for = |offset| asked.lock().expect("asked").contains(&(offset, page));
            assert!(!asked_for(monitor_at), "the monitor's page was asked for");
            let mut line = [0u8; 13];
            let start = device_memory_start(GUEST_RAM_BYTES).expect("device memory start");
            machine
                .read_guest_memory(start.checked_add(monitor_at).expect("address"), &mut line)
                .expect("read the monitor's line");
            assert_eq!(&line, b"lz-monitor-0\n");
            assert!(asked_for(monitor_at), "the resolver was not asked");
        };
        let text = run_guest_script_then(
            &vmlinux_path,
            rootfs_file,
            extra,
            "",
            SCRIPT,
            b"LZ-DONE",
            monitor_reads,
        );
        for needle in [
            format!("LZ-SIZE={}", len / 512),
            String::from("LZ-TAIL=lz-tail-0"),
            String::from("LZ-MNT=0"),
            String::from("LZ-EXEC=ran-42"),
            String::from("LZ-FSYNC=0"),
            String::from("LZ-READ=lz-data-42"),
            String::from("LZ-UMNT=0"),
        ] {
            assert!(
                text.contains(&needle),
                "the guest did not print {needle}\n--- hvc0 ---\n{text}"
            );
        }

        let asked = asked.lock().expect("asked");
        assert!(!asked.is_empty(), "the resolver was never called");
        let mut units = std::collections::BTreeSet::new();
        for &(offset, fault_len) in asked.iter() {
            assert!(
                offset.is_multiple_of(page) && fault_len == page && offset + fault_len <= len,
                "asked for {offset:#x}+{fault_len:#x} of {len:#x}"
            );
            assert!(
                units.insert(offset / UNIT),
                "asked again for the unit at {offset:#x}, which was supplied"
            );
        }
        // Both ways of supplying were used, and most of the image was never asked for.
        assert!(units.iter().any(|u| u % 2 == 0) && units.iter().any(|u| u % 2 == 1));
        assert!(
            (units.len() as u64) < len / UNIT / 2,
            "{} of {} units were asked for",
            units.len(),
            len / UNIT
        );
        assert!(
            fs::read(&image_path).expect("read the image") == before,
            "the guest's writes reached the image"
        );
    }

    pub(super) fn run_lazy_mapped_resolver_failure_ends_the_machine() {
        if !kvm_available() || !missing_watch_available() {
            return;
        }
        let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
            return;
        };

        // The guest's pmem driver reads the device when it finds it, so the boot touches a page
        // the resolver refuses, and the vCPU that waits on it ends the machine.
        let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "lazy-mapped-fails");
        let calls = Arc::new(AtomicUsize::new(0));
        let resolve = {
            let calls = Arc::clone(&calls);
            move |_: &MappedMemory, _: u64, _: u64| {
                calls.fetch_add(1, Ordering::AcqRel);
                Err(PlatformError::Backend(5))
            }
        };
        let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
        let mut machine = X86_64Machine::start(
            MachineConfig {
                ram_bytes: GUEST_RAM_BYTES,
                vcpus: 1,
                initrd: None,
                extra_cmdline: String::from("init=/sbin/vivid-init"),
                console: ConsoleConfig {
                    output_capacity: 64 * 1024,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(file_disk(rootfs_file, false)),
                output_capacity: 0,
                agent_channel: None,
                extra: ExtraDevices {
                    mapped: vec![Mapped::Lazy(LazyMapped {
                        len: PMEM_ALIGN,
                        missing: None,
                        prepare: None,
                        resolve: Box::new(resolve),
                    })],
                    ..Default::default()
                },
            },
            &mut kernel,
        )
        .expect("X86_64Machine::start (failing resolver)");

        let exit = machine.wait_exit(Instant::now() + BOOT_DEADLINE);
        assert!(
            matches!(
                exit,
                Some(MachineExit::Error {
                    vcpu: 0,
                    exit: FatalExit::Platform(_),
                })
            ),
            "{exit:?}"
        );
        assert!(calls.load(Ordering::Acquire) >= 1);
        machine.stop();
    }

    pub(super) fn run_mapped_memory_is_supplied_ahead_of_the_guest() {
        // Three mapped devices. The first, an ext4 image, is supplied whole before the machine
        // starts, from another thread: its resolver is never called. The second is left to its
        // resolver until the guest has read its first line, then supplied whole from another
        // thread while the guest runs: its resolver is not called again. The third is a file
        // and has nothing to supply.
        const UNIT: u64 = 64 * 1024;
        const FIRST: &str = "echo \"AH-HOST=$(head -n 1 /dev/pmem1)\"; echo AH\"\"-FIRST\n";
        const SCRIPT: &str = "mkdir /tmp/pm; mount -t ext4 -o dax /dev/pmem0 /tmp/pm; \
            echo \"AH-MNT=$?\"; echo \"AH-EXEC=$(/tmp/pm/bin/busybox echo ran-$((6*7)))\"; \
            echo ah-data-$((6*7)) > /tmp/pm/ah-file; sync; \
            echo \"AH-READ=$(cat /tmp/pm/ah-file)\"; \
            dd if=/dev/pmem1 of=/dev/null bs=1M 2>/dev/null; echo \"AH-DD=$?\"; \
            echo \"AH-END=$(dd if=/dev/pmem1 bs=512 skip=8191 count=1 2>/dev/null | head -n 1)\"; \
            echo guest-pmem1-0 > /dev/pmem1; sync; \
            echo \"AH-GUEST=$(head -n 1 /dev/pmem1)\"; echo AH\"\"-DONE\n";

        if !kvm_available() || !missing_watch_available() {
            return;
        }
        let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
            return;
        };

        let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "mapped-ahead");
        let image_path = tmp.path().join("image.ext4");
        fs::copy(&rootfs_path, &image_path).expect("copy the image");
        let len = fs::metadata(&image_path)
            .expect("image")
            .len()
            .next_multiple_of(PMEM_ALIGN);
        open_disk(&image_path, true)
            .set_len(len)
            .expect("pad the image");
        let image = fs::read(&image_path).expect("read the image");
        let second_path = tmp.path().join("second.img");
        let second_len = 2 * PMEM_ALIGN;
        create_marked_disk(
            &second_path,
            second_len / 512,
            &[(0, "host-pmem1-0\n"), (8191, "host-pmem1-end\n")],
        );
        let second = fs::read(&second_path).expect("read the second device's file");
        let small_path = tmp.path().join("small.img");
        create_marked_disk(&small_path, PMEM_ALIGN / 512, &[(0, "host-pmem2-0\n")]);

        // Each resolver maps 64 KiB of its file around the touch and counts its calls.
        let lazy = |path: &Path, len: u64, calls: &Arc<AtomicUsize>| {
            let (file, calls) = (open_disk(path, false), Arc::clone(calls));
            Mapped::Lazy(LazyMapped {
                len,
                missing: None,
                prepare: None,
                resolve: Box::new(move |memory, offset, _| {
                    calls.fetch_add(1, Ordering::AcqRel);
                    let unit = offset - offset % UNIT;
                    memory.map_piece(unit, file.as_fd(), unit, UNIT)
                }),
            })
        };
        let (image_calls, second_calls) =
            (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let cfg = mapped_machine_cfg(
            rootfs_file,
            vec![
                lazy(&image_path, len, &image_calls),
                lazy(&second_path, second_len, &second_calls),
                open_disk(&small_path, false).into(),
            ],
        );
        let lens = [len, second_len, PMEM_ALIGN];

        let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
        let prepared = X86_64Machine::build(cfg, &mut kernel).expect("X86_64Machine::build");
        let image_memory = prepared
            .mapped_memory(0)
            .expect("the first device's memory");
        let second_memory = prepared
            .mapped_memory(1)
            .expect("the second device's memory");
        assert!(
            prepared.mapped_memory(2).is_none(),
            "a device given as a file has memory to supply"
        );
        assert!(prepared.mapped_memory(3).is_none());

        let supply_whole = |memory: &MappedMemory, path: &Path, len: u64| {
            let (memory, file) = (memory.clone(), open_disk(path, false));
            thread::spawn(move || memory.map_piece(0, file.as_fd(), 0, len))
                .join()
                .expect("supplying thread")
        };
        assert_eq!(supply_whole(&image_memory, &image_path, len), Ok(()));

        let t0 = Instant::now();
        let mut machine = prepared.start().expect("PreparedMachine::start");
        assert!(machine.mapped_memory(2).is_none());
        if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + BOOT_DEADLINE) {
            guest_failure(machine, "guest did not print VIVID-FIXTURE-READY");
        }
        let deadline = Instant::now() + BOOT_DEADLINE;
        if !wait_console_after(&machine, b"VIVID-FIXTURE-READY", b"# ", deadline) {
            guest_failure(machine, "guest shell prompt did not appear");
        }
        write_all_console_input(&machine, FIRST.as_bytes(), deadline);
        if !machine.wait_console(b"AH-FIRST", deadline) {
            guest_failure(machine, "guest did not read the second device");
        }
        let calls_before = second_calls.load(Ordering::Acquire);
        assert!(
            calls_before >= 1,
            "the second device's resolver was never called"
        );

        // The handle the running machine gives is the same memory. Some of it is there already.
        let running_memory = machine
            .mapped_memory(1)
            .expect("the second device's memory");
        assert_eq!(
            supply_whole(&running_memory, &second_path, second_len),
            Ok(())
        );
        write_all_console_input(&machine, SCRIPT.as_bytes(), deadline);
        if !machine.wait_console(b"AH-DONE", deadline) {
            guest_failure(machine, "guest script did not finish");
        }
        let text = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
        for needle in [
            "AH-HOST=host-pmem1-0",
            "AH-MNT=0",
            "AH-EXEC=ran-42",
            "AH-READ=ah-data-42",
            "AH-DD=0",
            "AH-END=host-pmem1-end",
            "AH-GUEST=guest-pmem1-0",
        ] {
            assert!(
                text.contains(needle),
                "the guest did not print {needle}\n--- hvc0 ---\n{text}"
            );
        }
        assert_eq!(
            image_calls.load(Ordering::Acquire),
            0,
            "the resolver of memory supplied before the start was called"
        );
        assert_eq!(
            second_calls.load(Ordering::Acquire),
            calls_before,
            "the resolver was called for memory that had been supplied"
        );

        // Supplying again, by a mapping or by a copy, leaves what the guest wrote.
        machine.pause().expect("pause");
        let image_now = read_mapped(&machine, &lens, 0);
        let second_now = read_mapped(&machine, &lens, 1);
        assert!(image_now != image, "the guest wrote nothing to the image");
        assert!(second_now.starts_with(b"guest-pmem1-0\n"));
        assert!(second_now[14..] == second[14..]);
        let page = rvisor_kernel_platform::dirty_page_bytes();
        // The guest read all of the second device. What was supplied ahead of it is still the
        // file's: the machine's own pages are the one the guest wrote and one for each call
        // of the resolver, at most.
        let kept: u64 = capture_mapped(&machine, 1, second_len)
            .iter()
            .map(|(_, bytes)| bytes.len() as u64)
            .sum();
        assert!(
            kept >= page && kept <= (calls_before as u64 + 1) * page,
            "{kept} bytes of the second device are the machine's own after {calls_before} calls"
        );
        assert_eq!(supply_whole(&image_memory, &image_path, len), Ok(()));
        assert_eq!(
            supply_whole(&second_memory, &second_path, second_len),
            Ok(())
        );
        assert_eq!(second_memory.fill(0, &vec![0xaa; page as usize]), Ok(()));
        assert!(read_mapped(&machine, &lens, 0) == image_now);
        assert!(read_mapped(&machine, &lens, 1) == second_now);
        machine.resume();

        let reset_deadline = Instant::now() + RESET_DEADLINE;
        write_all_console_input(&machine, b"reboot -f\n", reset_deadline);
        if machine.wait_exit(reset_deadline) != Some(MachineExit::Reset) {
            guest_failure(machine, "reboot -f did not reset the machine");
        }
        machine.stop();
        drop(machine);

        // A handle does not outlive the machine's memory.
        assert_eq!(
            supply_whole(&image_memory, &image_path, len),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            second_memory.fill(0, &vec![0u8; page as usize]),
            Err(PlatformError::InvalidArgument)
        );
        assert!(
            fs::read(&image_path).expect("read the image") == image,
            "the guest's writes reached the image"
        );
        assert!(fs::read(&second_path).expect("read the second device's file") == second);
    }

    /// What `save_mapped` handed over for one device, in the order given.
    type Captured = Vec<(u64, Vec<u8>)>;

    /// Runs `save_mapped` on a paused machine and checks the shape of what it hands over:
    /// whole host pages inside the device, in ascending order.
    fn capture_mapped(machine: &X86_64Machine, index: usize, len: u64) -> Captured {
        let page = rvisor_kernel_platform::dirty_page_bytes();
        let mut captured = Captured::new();
        let mut end = 0;
        machine
            .save_mapped(index, &mut |offset, bytes| {
                let bytes_len = bytes.len() as u64;
                assert!(
                    offset >= end
                        && offset.is_multiple_of(page)
                        && bytes_len != 0
                        && bytes_len.is_multiple_of(page)
                        && offset + bytes_len <= len,
                    "save_mapped gave {offset:#x}+{bytes_len:#x} after {end:#x} of {len:#x}"
                );
                end = offset + bytes_len;
                captured.push((offset, bytes.to_vec()));
                Ok(())
            })
            .expect("save_mapped");
        captured
    }

    fn overlay(image: &mut [u8], captured: &Captured) {
        for (offset, bytes) in captured {
            image[*offset as usize..][..bytes.len()].copy_from_slice(bytes);
        }
    }

    fn captured_holds(captured: &Captured, needle: &[u8]) -> bool {
        captured
            .iter()
            .any(|(_, bytes)| bytes.windows(needle.len()).any(|w| w == needle))
    }

    /// The memory of the `index`th mapped device of a machine whose devices are `lens` long.
    fn read_mapped(machine: &X86_64Machine, lens: &[u64], index: usize) -> Vec<u8> {
        let start = device_memory_start(GUEST_RAM_BYTES).expect("device memory start");
        let before: u64 = lens[..index].iter().sum();
        let mut memory = vec![0u8; lens[index] as usize];
        machine
            .read_guest_memory(
                start.checked_add(before).expect("mapped device address"),
                &mut memory,
            )
            .expect("read a mapped device's memory");
        memory
    }

    const RESTORE_UNIT: u64 = 64 * 1024;

    /// A resolver for memory that reads as `file` with `captured` over it. A 64 KiB unit that
    /// holds a captured page is copied in, any other is mapped from the file; each unit
    /// supplied is noted in `supplied` with whether it was copied.
    fn restoring_resolver(
        file: File,
        captured: &Captured,
        supplied: &Arc<Mutex<Vec<(u64, bool)>>>,
    ) -> MappedResolver {
        let captured = captured.clone();
        let supplied = Arc::clone(supplied);
        Box::new(move |memory, offset, _| {
            let unit = offset - offset % RESTORE_UNIT;
            let mut bytes = vec![0u8; RESTORE_UNIT as usize];
            file.read_exact_at(&mut bytes, unit)
                .map_err(|_| PlatformError::InvalidArgument)?;
            let mut copied = false;
            for (start, page) in &captured {
                let end = start + page.len() as u64;
                let (from, to) = ((*start).max(unit), end.min(unit + RESTORE_UNIT));
                if from < to {
                    bytes[(from - unit) as usize..(to - unit) as usize]
                        .copy_from_slice(&page[(from - start) as usize..(to - start) as usize]);
                    copied = true;
                }
            }
            supplied.lock().expect("supplied").push((unit, copied));
            if copied {
                memory.fill(unit, &bytes)
            } else {
                memory.map_piece(unit, file.as_fd(), unit, RESTORE_UNIT)
            }
        })
    }

    fn mapped_machine_cfg(root: File, mapped: Vec<Mapped>) -> MachineConfig {
        MachineConfig {
            ram_bytes: GUEST_RAM_BYTES,
            vcpus: 1,
            initrd: None,
            extra_cmdline: String::from("init=/sbin/vivid-init"),
            console: ConsoleConfig {
                output_capacity: 64 * 1024,
                input_capacity: 4096,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: Some(file_disk(root, false)),
            output_capacity: 0,
            agent_channel: None,
            extra: ExtraDevices {
                mapped,
                ..Default::default()
            },
        }
    }

    pub(super) fn run_lazy_mapped_device_watches_only_its_missing_ranges() {
        // `pmem0` is 4 MiB in four parts of 1 MiB: nothing, a file piece placed while the
        // machine is built, the range its resolver supplies, nothing. `pmem1` has no range for
        // its resolver and is placed whole. The file behind `pmem0` has a line in every part,
        // so a part that has to read as zeroes shows if the file reaches it.
        const MIB: u64 = 1 << 20;
        const LEN: u64 = 4 * MIB;
        const FILLED_AT: u64 = 3 * MIB + 4196;
        const ZEROED_AT: u64 = 3 * MIB + 2 * 4096;
        const REFUSED: Result<(), PlatformError> = Err(PlatformError::InvalidArgument);

        if !kvm_available() || !missing_watch_available() {
            return;
        }
        let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
            return;
        };

        let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "mapped-ranges");
        let root_path = tmp.path().join("rootfs.ext4");
        let parts_path = tmp.path().join("parts.img");
        create_marked_disk(
            &parts_path,
            LEN / 512,
            &[
                (0, "host-hole-0\n"),
                (2048, "host-resident-0\n"),
                (2056, "host-resident-1\n"),
                (4096, "host-missing-0\n"),
                (6144, "host-hole-3\n"),
            ],
        );
        let whole_path = tmp.path().join("whole.img");
        create_marked_disk(&whole_path, PMEM_ALIGN / 512, &[(0, "host-whole-0\n")]);
        let lens = [LEN, PMEM_ALIGN];
        let parts = fs::read(&parts_path).expect("read the parts file");
        let page = rvisor_kernel_platform::dirty_page_bytes();
        let pages_of = |kept: &Captured| -> Captured {
            kept.iter()
                .flat_map(|(at, bytes)| {
                    (*at..)
                        .step_by(page as usize)
                        .zip(bytes.chunks(page as usize).map(<[u8]>::to_vec))
                })
                .collect()
        };

        // Ranges that are not whole pages inside the device and apart from each other are
        // refused by a start, and by a restore before the saved state or RAM is looked at.
        let lazy_cfg = |missing: Vec<(u64, u64)>, prepare: Option<MappedPrepare>| {
            mapped_machine_cfg(
                open_disk(&root_path, true),
                vec![Mapped::Lazy(LazyMapped {
                    len: LEN,
                    missing: Some(missing),
                    prepare,
                    resolve: Box::new(|_, _, _| Ok(())),
                })],
            )
        };
        for (missing, error) in [
            (vec![(0, 0)], Error::RamPieceEmpty),
            (
                vec![(1, page)],
                Error::RamPieceNotAligned {
                    field: "image_offset",
                    value: 1,
                    align: page,
                },
            ),
            (
                vec![(0, page + 1)],
                Error::RamPieceNotAligned {
                    field: "len",
                    value: page + 1,
                    align: page,
                },
            ),
            (
                vec![(LEN, page)],
                Error::RamPieceOutOfBounds {
                    image_offset: LEN,
                    len: page,
                    ram_bytes: LEN,
                },
            ),
            (vec![(0, 2 * page), (page, page)], Error::RamPieceOverlap),
        ] {
            let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
            let started = X86_64Machine::start(lazy_cfg(missing.clone(), None), &mut kernel);
            assert_eq!(started.err(), Some(error), "{missing:?}");
            let mut ram = CountingReader::new(&[0u8; 16]);
            let restored = X86_64Machine::restore(
                lazy_cfg(missing.clone(), None),
                b"not a saved machine",
                &mut ram,
            );
            assert_eq!(restored.err(), Some(error), "{missing:?}");
            assert_eq!(ram.bytes_read, 0);
        }
        // A `prepare` that fails is the start's error.
        let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
        let failing: MappedPrepare = Box::new(|_| Err(PlatformError::Backend(5)));
        let started = X86_64Machine::start(lazy_cfg(Vec::new(), Some(failing)), &mut kernel);
        assert_eq!(
            started.err(),
            Some(Error::Platform(PlatformError::Backend(5)))
        );

        // `pmem0` as a start or a restore gives it. While the machine is built: the file piece
        // and two lines copied in, the same at a restore as at the start, then the pages `kept`
        // has outside the resolver's range over them. The resolver has the rest, in 64 KiB
        // units, with `kept` over the file.
        let parts_device = |kept: &Captured, supplied: &Arc<Mutex<Vec<(u64, bool)>>>| {
            let file = open_disk(&parts_path, false);
            let outside: Captured = pages_of(kept)
                .into_iter()
                .filter(|(at, _)| !(2 * MIB..3 * MIB).contains(at))
                .collect();
            let prepare = move |memory: &MappedMemory| {
                // Nothing is placed in the resolver's range ahead of its watch.
                assert_eq!(
                    memory.map_piece(2 * MIB, file.as_fd(), 2 * MIB, RESTORE_UNIT),
                    REFUSED
                );
                assert_eq!(memory.fill(2 * MIB - 2, &[1, 2, 3, 4]), REFUSED);
                // The file piece in two halves, the upper first.
                for at in [MIB + MIB / 2, MIB] {
                    memory.map_piece(at, file.as_fd(), at, MIB / 2)?;
                }
                memory.fill(FILLED_AT, b"host-filled-0\n")?;
                memory.fill(ZEROED_AT, b"host-zeroed-0\n")?;
                for (at, bytes) in &outside {
                    memory.fill(*at, bytes)?;
                }
                Ok(())
            };
            Mapped::Lazy(LazyMapped {
                len: LEN,
                missing: Some(vec![(2 * MIB + MIB / 2, MIB / 2), (2 * MIB, MIB / 2)]),
                prepare: Some(Box::new(prepare)),
                resolve: restoring_resolver(open_disk(&parts_path, false), kept, supplied),
            })
        };
        let whole_calls = Arc::new(AtomicUsize::new(0));
        let whole_device = || {
            let (file, calls) = (open_disk(&whole_path, false), Arc::clone(&whole_calls));
            Mapped::Lazy(LazyMapped {
                len: PMEM_ALIGN,
                missing: Some(Vec::new()),
                prepare: Some(Box::new(move |memory| {
                    memory.map_piece(0, file.as_fd(), 0, PMEM_ALIGN)
                })),
                resolve: Box::new(move |_, _, _| {
                    calls.fetch_add(1, Ordering::AcqRel);
                    Err(PlatformError::Backend(5))
                }),
            })
        };

        let supplied = Arc::new(Mutex::new(Vec::new()));
        let cfg = mapped_machine_cfg(
            rootfs_file,
            vec![parts_device(&Captured::new(), &supplied), whole_device()],
        );
        let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
        let prepared = X86_64Machine::build(cfg, &mut kernel).expect("X86_64Machine::build");

        // Built, a handle supplies the resolver's range and nothing else.
        let memory = prepared
            .mapped_memory(0)
            .expect("the first device's memory");
        let parts_file = open_disk(&parts_path, false);
        let a_page = vec![0xaa_u8; page as usize];
        let last_unit = 3 * MIB - RESTORE_UNIT;
        assert_eq!(memory.map_piece(0, parts_file.as_fd(), 0, page), REFUSED);
        assert_eq!(
            memory.map_piece(MIB, parts_file.as_fd(), MIB, page),
            REFUSED
        );
        assert_eq!(memory.fill(3 * MIB, &a_page), REFUSED);
        assert_eq!(
            memory.map_piece(3 * MIB - page, parts_file.as_fd(), 3 * MIB - page, 2 * page),
            REFUSED
        );
        assert_eq!(
            memory.map_piece(last_unit, parts_file.as_fd(), last_unit, RESTORE_UNIT),
            Ok(())
        );
        // The two ranges given are one: a supply across where they meet is inside it.
        let meet = 2 * MIB + MIB / 2 - page;
        assert_eq!(
            memory.map_piece(meet, parts_file.as_fd(), meet, 2 * page),
            Ok(())
        );
        let whole_memory = prepared
            .mapped_memory(1)
            .expect("the second device's memory");
        let whole_file = open_disk(&whole_path, false);
        assert_eq!(
            whole_memory.map_piece(0, whole_file.as_fd(), 0, page),
            REFUSED
        );
        assert_eq!(whole_memory.fill(0, &a_page), REFUSED);

        let t0 = Instant::now();
        let mut machine = prepared.start().expect("PreparedMachine::start");
        if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + BOOT_DEADLINE) {
            guest_failure(machine, "guest did not print VIVID-FIXTURE-READY");
        }
        let deadline = Instant::now() + BOOT_DEADLINE;
        wait_prompt_after(&mut machine, b"VIVID-FIXTURE-READY", deadline, "boot");

        // The guest reads every part, writes a line where nothing was and zeroes over the
        // first page of the file piece and over the second line copied in, and then reads the
        // whole device.
        write_console_with_tail(
            &mut machine,
            b"z() { dd if=/dev/pmem0 bs=512 skip=$1 count=$2 2>/dev/null | /bin/busybox tr -d '\\000' | wc -c; }\n\
              l() { dd if=/dev/pmem0 bs=512 skip=$1 count=1 2>/dev/null | head -n 1; }\n\
              f() { dd if=/dev/pmem0 bs=1 skip=3149924 count=14 2>/dev/null; }\n\
              H0=$(z 0 2048); H3=$(z 6144 8); C=$(z 2048 8); R=$(l 2048); M=$(l 4096); F=$(f)\n\
              P=$(head -n 1 /dev/pmem1); Y=$(l 6160)\n\
              echo guest-hole-0 | dd of=/dev/pmem0 bs=512 seek=16 conv=notrunc 2>/dev/null\n\
              dd if=/dev/zero of=/dev/pmem0 bs=4096 seek=256 count=1 conv=notrunc 2>/dev/null\n\
              dd if=/dev/zero of=/dev/pmem0 bs=4096 seek=770 count=1 conv=notrunc 2>/dev/null\n\
              sync; dd if=/dev/pmem0 of=/dev/null bs=1M 2>/dev/null; D=$?\n\
              echo \"HO\"\"LE:H0=$H0:H3=$H3:C=$C:R=$R:M=$M:F=$F:P=$P:Y=$Y:D=$D:G=$(l 16):Z=$(z 2048 8):X=$(z 6160 8):END\"\n",
            deadline,
            "the guest's reads and writes",
        );
        let line = wait_console_line_containing(&mut machine, "HOLE:", ":END", deadline, "marker");
        wait_prompt_after(&mut machine, line.as_bytes(), deadline, "HOLE");
        for (key, value) in [
            ("H0=", "0"),
            ("H3=", "0"),
            // The count is of bytes that are not zero: the file piece's first page has its line.
            ("C=", "16"),
            ("R=", "host-resident-0"),
            ("M=", "host-missing-0"),
            ("F=", "host-filled-0"),
            ("P=", "host-whole-0"),
            ("Y=", "host-zeroed-0"),
            ("D=", "0"),
            ("G=", "guest-hole-0"),
            ("Z=", "0"),
            ("X=", "0"),
        ] {
            assert_eq!(extract_field(&line, key).trim(), value, "{key} in {line:?}");
        }
        let running = machine.mapped_memory(0).expect("the first device's memory");
        assert_eq!(running.map_piece(0, parts_file.as_fd(), 0, page), REFUSED);

        machine.pause().expect("pause");
        let state = machine.save_state().expect("save_state");
        let mut ram = Vec::new();
        machine.save_ram(&mut ram).expect("save_ram");
        let kept = capture_mapped(&machine, 0, LEN);

        // The device's memory is its parts with what was written: zeroes where nothing was
        // placed, whatever the file holds there.
        let mut base = vec![0u8; LEN as usize];
        base[MIB as usize..3 * MIB as usize]
            .copy_from_slice(&parts[MIB as usize..3 * MIB as usize]);
        let mut expect = base.clone();
        expect[FILLED_AT as usize..][..14].copy_from_slice(b"host-filled-0\n");
        expect[8192..][..13].copy_from_slice(b"guest-hole-0\n");
        expect[MIB as usize..][..page as usize].fill(0);
        assert!(
            read_mapped(&machine, &lens, 0) == expect,
            "pmem0 does not read as its parts with the guest's writes over them"
        );
        // What was handed over, laid over the parts, is that memory.
        overlay(&mut base, &kept);
        assert!(
            base == expect,
            "the parts with the saved pages over them are not the device's memory"
        );
        // Outside the file piece and the resolver's range the guest read every page, and
        // three are handed over: the one it wrote and the two `prepare` copied bytes into. A
        // page of zeroes where nothing was placed is not.
        let kept_pages = pages_of(&kept);
        let outside: Vec<u64> = kept_pages
            .iter()
            .map(|&(at, _)| at)
            .filter(|at| !(MIB..3 * MIB).contains(at))
            .collect();
        assert_eq!(outside, [8192, 3 * MIB + 4096, ZEROED_AT]);
        // The pages of zeroes the guest wrote over the file piece and over the line copied in
        // are handed over: what a restore places there again is not zeroes.
        for zeroed in [MIB, ZEROED_AT] {
            assert!(
                kept_pages
                    .iter()
                    .any(|(at, bytes)| *at == zeroed && bytes.iter().all(|&byte| byte == 0)),
                "the zeroed page at {zeroed:#x} was not handed over"
            );
        }
        assert!(
            capture_mapped(&machine, 1, PMEM_ALIGN).is_empty(),
            "a device that was only read handed pages over"
        );
        // The resolver was asked for its range only, and not for the unit supplied ahead.
        let in_its_range = |supplied: &Arc<Mutex<Vec<(u64, bool)>>>| {
            let units: Vec<u64> = supplied
                .lock()
                .expect("supplied")
                .iter()
                .map(|&(unit, _)| unit)
                .collect();
            assert!(
                !units.is_empty() && units.iter().all(|unit| (2 * MIB..3 * MIB).contains(unit)),
                "the resolver supplied {units:x?}"
            );
            units
        };
        assert!(!in_its_range(&supplied).contains(&last_unit));
        assert_eq!(whole_calls.load(Ordering::Acquire), 0);
        assert_eq!(machine.stop(), MachineExit::Stopped);
        drop(machine);
        assert_eq!(
            memory.map_piece(last_unit, parts_file.as_fd(), last_unit, RESTORE_UNIT),
            REFUSED
        );
        assert!(fs::read(&parts_path).expect("read the parts file") == parts);

        // A restore gives the same parts and the saved pages, and the guest reads what it
        // read before.
        let supplied = Arc::new(Mutex::new(Vec::new()));
        let cfg = mapped_machine_cfg(
            open_disk(&root_path, true),
            vec![parts_device(&kept, &supplied), whole_device()],
        );
        let mut machine = X86_64Machine::restore(cfg, &state, &mut Cursor::new(&ram))
            .expect("restore with the saved mapped memory")
            .start()
            .expect("start the restored machine");
        let deadline = Instant::now() + BOOT_DEADLINE;
        write_console_with_tail(
            &mut machine,
            b"echo 3 > /proc/sys/vm/drop_caches\n\
              echo \"AG\"\"AIN:G=$(l 16):Z=$(z 2048 8):X=$(z 6160 8):S=$(l 2056):M=$(l 4096):F=$(f):P=$(head -n 1 /dev/pmem1):END\"\n",
            deadline,
            "checks after the restore",
        );
        let line = wait_console_line_containing(&mut machine, "AGAIN:", ":END", deadline, "marker");
        wait_prompt_after(&mut machine, line.as_bytes(), deadline, "AGAIN");
        for (key, value) in [
            ("G=", "guest-hole-0"),
            ("Z=", "0"),
            ("X=", "0"),
            ("S=", "host-resident-1"),
            ("M=", "host-missing-0"),
            ("F=", "host-filled-0"),
            ("P=", "host-whole-0"),
        ] {
            assert_eq!(extract_field(&line, key).trim(), value, "{key} in {line:?}");
        }
        machine.pause().expect("pause");
        assert!(
            read_mapped(&machine, &lens, 0) == expect,
            "the restored pmem0 does not read as it did at the save"
        );
        in_its_range(&supplied);
        assert_eq!(whole_calls.load(Ordering::Acquire), 0);
        assert_eq!(machine.stop(), MachineExit::Stopped);
    }

    pub(super) fn run_mapped_file_length_is_checked_and_memory_only_read_is_not_saved() {
        const BAD_LENGTH: Error =
            Error::Device("a mapped file's length is not a non-zero multiple of 2 MiB");

        if !kvm_available() {
            return;
        }
        let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
            return;
        };

        let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "mapped-file-checks");
        let root_path = tmp.path().join("rootfs.ext4");
        let mapped_path = tmp.path().join("mapped.img");
        File::create_new(&mapped_path).expect("create the mapped file");
        let make_cfg = |root: File, mapped_len: u64| {
            let mapped = open_disk(&mapped_path, true);
            mapped.set_len(mapped_len).expect("size the mapped file");
            if mapped_len != 0 {
                mapped
                    .write_all_at(b"host-mapped-0\n", 0)
                    .expect("mark the mapped file");
            }
            mapped_machine_cfg(root, vec![mapped.into()])
        };

        // Refused for what the configuration asks: by a start, and by a restore before the
        // saved state or RAM is looked at.
        for len in [0, 4096, PMEM_ALIGN - 4096, PMEM_ALIGN + 4096] {
            let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
            let started =
                X86_64Machine::start(make_cfg(open_disk(&root_path, true), len), &mut kernel);
            assert_eq!(started.err(), Some(BAD_LENGTH), "length {len}");

            let mut ram = CountingReader::new(&[0u8; 16]);
            let restored = X86_64Machine::restore(
                make_cfg(open_disk(&root_path, true), len),
                b"not a saved machine",
                &mut ram,
            );
            assert_eq!(restored.err(), Some(BAD_LENGTH), "length {len}");
            assert_eq!(ram.bytes_read, 0);
            let restored = X86_64Machine::restore_mapped(
                make_cfg(open_disk(&root_path, true), len),
                b"not a saved machine",
                &[],
            );
            assert_eq!(restored.err(), Some(BAD_LENGTH), "length {len}");
        }

        let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
        let t0 = Instant::now();
        let mut machine = X86_64Machine::start(make_cfg(rootfs_file, PMEM_ALIGN), &mut kernel)
            .expect("X86_64Machine::start (mapped file checks)");
        if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + BOOT_DEADLINE) {
            guest_failure(machine, "guest did not print VIVID-FIXTURE-READY");
        }
        let deadline = Instant::now() + BOOT_DEADLINE;
        wait_prompt_after(&mut machine, b"VIVID-FIXTURE-READY", deadline, "boot");
        write_console_with_tail(
            &mut machine,
            b"echo \"RE\"\"AD:L=$(head -n 1 /dev/pmem0):END\"\n",
            deadline,
            "read the device",
        );
        let read =
            wait_console_line_containing(&mut machine, "READ:", ":END", deadline, "read marker");
        assert_eq!(extract_field(&read, "L="), "host-mapped-0");

        // A device may be handed a buffer in the mapped file's memory, so the monitor reads it
        // like RAM, at the address the layout gives the first mapped file.
        let memory = read_mapped(&machine, &[PMEM_ALIGN], 0);
        assert_eq!(&memory[..14], b"host-mapped-0\n");

        let refused = machine.save_mapped(0, &mut |_, _| panic!("handed a page while running"));
        assert_eq!(refused, Err(Error::NotPaused));
        machine.pause().expect("pause");
        let refused = machine.save_mapped(1, &mut |_, _| panic!("handed a page of no device"));
        assert_eq!(
            refused,
            Err(Error::Device("no mapped device at this index"))
        );
        // The guest's driver, the guest's read and the monitor's read all left the pages the
        // file's own, so there is nothing to keep, and the machine saves like any other.
        assert_eq!(capture_mapped(&machine, 0, PMEM_ALIGN), Captured::new());
        machine.save_state().expect("save_state");
        machine.resume();
        machine.stop();
    }

    pub(super) fn run_snapshot_and_restore_keep_mapped_memory() {
        if !kvm_available() || !missing_watch_available() {
            return;
        }
        let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
            return;
        };

        // `pmem0` is a copy of the fixture's ext4 image, `pmem1` a small file with one line.
        let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "mapped-snapshot");
        let root_path = tmp.path().join("rootfs.ext4");
        let image_path = tmp.path().join("image.ext4");
        fs::copy(&rootfs_path, &image_path).expect("copy the image");
        let len = fs::metadata(&image_path)
            .expect("image")
            .len()
            .next_multiple_of(PMEM_ALIGN);
        open_disk(&image_path, true)
            .set_len(len)
            .expect("pad the image");
        let small_path = tmp.path().join("small.img");
        create_marked_disk(&small_path, PMEM_ALIGN / 512, &[(0, "host-pmem1-0\n")]);
        let lens = [len, PMEM_ALIGN];
        let image = fs::read(&image_path).expect("read the image");
        let small = fs::read(&small_path).expect("read the small file");
        let image_file = || Mapped::from(open_disk(&image_path, false));
        let small_file = || Mapped::from(open_disk(&small_path, false));

        let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
        let t0 = Instant::now();
        let mut machine = X86_64Machine::start(
            mapped_machine_cfg(rootfs_file, vec![image_file(), small_file()]),
            &mut kernel,
        )
        .expect("X86_64Machine::start (mapped snapshot)");
        if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + BOOT_DEADLINE) {
            guest_failure(machine, "guest did not print VIVID-FIXTURE-READY");
        }
        let deadline = Instant::now() + BOOT_DEADLINE;
        wait_prompt_after(&mut machine, b"VIVID-FIXTURE-READY", deadline, "boot");

        // The guest has the filesystem mounted with `dax`, a file it wrote there open on fd 4,
        // and its own first line on `pmem1`.
        write_console_with_tail(
            &mut machine,
            b"mkdir /tmp/pm; mount -t ext4 -o dax /dev/pmem0 /tmp/pm; M=$?\n\
              echo before-$((6*7)) > /tmp/pm/kept; sync\n\
              exec 4</tmp/pm/kept\n\
              echo guest-pmem1-0 > /dev/pmem1; sync\n\
              echo \"PR\"\"EP:M=$M:END\"\n",
            deadline,
            "setup before the save",
        );
        let prep =
            wait_console_line_containing(&mut machine, "PREP:", ":END", deadline, "setup marker");
        wait_prompt_after(&mut machine, prep.as_bytes(), deadline, "PREP");
        assert_eq!(extract_field(&prep, "M="), "0");

        machine.pause().expect("pause");
        let state = machine.save_state().expect("save_state");
        let mut ram = Vec::new();
        machine.save_ram(&mut ram).expect("save_ram");
        let kept = [
            capture_mapped(&machine, 0, lens[0]),
            capture_mapped(&machine, 1, lens[1]),
        ];
        // An error from the sink ends the save with that error.
        let mut calls = 0;
        let failed = machine.save_mapped(0, &mut |_, _| {
            calls += 1;
            Err(Error::Io(io::ErrorKind::StorageFull))
        });
        assert_eq!(failed, Err(Error::Io(io::ErrorKind::StorageFull)));
        assert_eq!(calls, 1);

        // What was handed over, laid over the files, is the devices' memory: nothing the guest
        // wrote is missing. It is the guest's writes and little else.
        let mut expect = [image.clone(), small.clone()];
        for index in 0..2 {
            overlay(&mut expect[index], &kept[index]);
            assert!(
                read_mapped(&machine, &lens, index) == expect[index],
                "pmem{index}: the file with the saved pages over it is not the device's memory"
            );
        }
        assert!(captured_holds(&kept[0], b"before-42\n"));
        let kept_bytes: u64 = kept[0].iter().map(|(_, b)| b.len() as u64).sum();
        assert!(
            kept_bytes < lens[0] / 2,
            "{kept_bytes} of {} bytes were kept",
            lens[0]
        );
        let page = rvisor_kernel_platform::dirty_page_bytes() as usize;
        assert_eq!(kept[1].len(), 1, "{:?}", kept[1].iter().map(|k| k.0));
        assert_eq!(kept[1][0].0, 0);
        assert_eq!(kept[1][0].1.len(), page);
        assert!(kept[1][0].1.starts_with(b"guest-pmem1-0\n"));
        assert_eq!(machine.stop(), MachineExit::Stopped);
        drop(machine);
        assert!(fs::read(&image_path).expect("read the image") == image);
        assert_eq!(disk_line(&small_path, 0), "host-pmem1-0\n");

        // A machine with another list of mapped devices is not the one that was saved.
        let refused = |mapped: Vec<Mapped>, field: &'static str| {
            let cfg = mapped_machine_cfg(open_disk(&root_path, true), mapped);
            let mut reader = CountingReader::new(&ram);
            match X86_64Machine::restore(cfg, &state, &mut reader) {
                Err(err) => assert_eq!(err, Error::SnapshotConfigMismatch { field }),
                Ok(_) => panic!("restore with a differing {field} was accepted"),
            }
            assert_eq!(reader.bytes_read, 0);
        };
        refused(Vec::new(), "extra.mapped");
        refused(vec![image_file()], "extra.mapped");
        refused(
            vec![image_file(), small_file(), small_file()],
            "extra.mapped",
        );
        refused(vec![small_file(), image_file()], "extra.mapped.len");
        refused(vec![image_file(), image_file()], "extra.mapped.len");

        // Each mapped device's saved transport is checked against the device it is restored
        // into, before any RAM is read: with the root disk's record in its place, each mapped
        // device in turn is handed the state of a block device.
        let mut pos = snapshot_section_bounds(&state)[3].0 + 7 + 4;
        let mut records = Vec::new();
        for _ in 0..4 {
            let len = u32::from_le_bytes(state[pos..pos + 4].try_into().expect("u32")) as usize;
            records.push(pos + 4..pos + 4 + len);
            pos += 4 + len;
        }
        for mapped_record in &records[2..] {
            assert_eq!(records[1].len(), mapped_record.len());
            let mut replaced = state.clone();
            replaced.copy_within(records[1].clone(), mapped_record.start);
            let cfg = mapped_machine_cfg(
                open_disk(&root_path, true),
                vec![image_file(), small_file()],
            );
            let mut reader = CountingReader::new(&ram);
            match X86_64Machine::restore(cfg, &replaced, &mut reader) {
                Err(Error::SnapshotMalformed(_)) => {}
                Err(err) => panic!("replaced mapped transport: unexpected error {err:?}"),
                Ok(_) => panic!("a block device's state for a mapped device was accepted"),
            }
            assert_eq!(reader.bytes_read, 0);
        }

        // The restored machine's mapped memory starts empty. Each resolver supplies what its
        // file holds with the saved pages over it.
        let supplied = [
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(Mutex::new(Vec::new())),
        ];
        let cfg = mapped_machine_cfg(
            open_disk(&root_path, true),
            vec![
                Mapped::Lazy(LazyMapped {
                    len: lens[0],
                    missing: None,
                    prepare: None,
                    resolve: restoring_resolver(
                        open_disk(&image_path, false),
                        &kept[0],
                        &supplied[0],
                    ),
                }),
                Mapped::Lazy(LazyMapped {
                    len: lens[1],
                    missing: None,
                    prepare: None,
                    resolve: restoring_resolver(
                        open_disk(&small_path, false),
                        &kept[1],
                        &supplied[1],
                    ),
                }),
            ],
        );
        let mut machine = X86_64Machine::restore(cfg, &state, &mut Cursor::new(&ram))
            .expect("restore with the saved mapped memory")
            .start()
            .expect("start the restored machine");

        // The open file still reads what was written before the save, a program the guest had
        // not run yet runs from the mount, the line on `pmem1` is the guest's, and a write and
        // a flush after the restore succeed.
        let deadline = Instant::now() + BOOT_DEADLINE;
        write_console_with_tail(
            &mut machine,
            b"K=$(cat <&4)\n\
              X=$(/tmp/pm/bin/busybox echo ran-$((6*7)))\n\
              echo 3 > /proc/sys/vm/drop_caches\n\
              P=$(head -n 1 /dev/pmem1)\n\
              echo after-$((6*7)) > /tmp/pm/later; sync; W=$?\n\
              echo \"CH\"\"K:K=$K:X=$X:P=$P:W=$W:END\"\n",
            deadline,
            "checks after the restore",
        );
        let chk =
            wait_console_line_containing(&mut machine, "CHK:", ":END", deadline, "check marker");
        wait_prompt_after(&mut machine, chk.as_bytes(), deadline, "CHK");
        assert_eq!(extract_field(&chk, "K="), "before-42");
        assert_eq!(extract_field(&chk, "X="), "ran-42");
        assert_eq!(extract_field(&chk, "P="), "guest-pmem1-0");
        assert_eq!(extract_field(&chk, "W="), "0");
        assert_eq!(
            *supplied[1].lock().expect("supplied"),
            [(0, true)],
            "the read of pmem1 after the restore did not come from its resolver"
        );

        // A second save keeps the pages this machine holds alone: those its resolver copied in,
        // those the guest wrote since, and the page of each first touch the machine waited for
        // (the host takes such a page for writing, so even one mapped from the file and only
        // read is the machine's own afterwards). The rest of a unit mapped from the file is
        // not kept, and neither is a unit nobody has touched.
        machine.pause().expect("pause");
        let before_save = supplied[0].lock().expect("supplied").clone();
        let kept_again = capture_mapped(&machine, 0, lens[0]);
        assert!(captured_holds(&kept_again, b"after-42\n"));
        let mapped_units = before_save.iter().filter(|&&(_, copied)| !copied).count() as u64;
        let mut kept_of_mapped = 0;
        for (start, bytes) in &kept_again {
            for at in (*start..start + bytes.len() as u64).step_by(page) {
                let unit = at - at % RESTORE_UNIT;
                match before_save.iter().find(|&&(u, _)| u == unit) {
                    Some(&(_, copied)) => kept_of_mapped += u64::from(!copied),
                    None => panic!("kept {at:#x}, in a unit that was never supplied"),
                }
            }
        }
        assert!(mapped_units != 0, "no unit was mapped from the file");
        assert!(
            kept_of_mapped * page as u64 * 2 < mapped_units * RESTORE_UNIT,
            "{kept_of_mapped} pages were kept of {mapped_units} units mapped from the file"
        );
        overlay(&mut expect[0], &kept_again);
        assert!(
            read_mapped(&machine, &lens, 0) == expect[0],
            "pmem0: the second save's pages over the first's are not the device's memory"
        );
        let units: Vec<u64> = supplied[0]
            .lock()
            .expect("supplied")
            .iter()
            .map(|&(unit, _)| unit)
            .collect();
        let distinct: std::collections::BTreeSet<u64> = units.iter().copied().collect();
        assert_eq!(units.len(), distinct.len(), "a unit was supplied twice");
        assert_eq!(machine.stop(), MachineExit::Stopped);
        drop(machine);
        assert!(fs::read(&image_path).expect("read the image") == image);
        assert_eq!(disk_line(&small_path, 0), "host-pmem1-0\n");
    }

    pub(super) fn run_snapshot_and_restore_keep_extra_disks() {
        if !kvm_available() {
            return;
        }
        let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
            return;
        };

        let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "extra-disks-snapshot");
        let root_path = tmp.path().join("rootfs.ext4");
        let ro_path = tmp.path().join("ro.img");
        let rw_path = tmp.path().join("rw.img");
        // Sector 2000 of the read-only disk is far from anything the guest reads before the
        // save, so reading it afterwards is a request to the restored device.
        create_marked_disk(&ro_path, 4096, &[(2000, "host-ro-2000\n")]);
        create_marked_disk(&rw_path, 2048, &[(0, "host-rw-0\n"), (1, "host-rw-1\n")]);

        let make_cfg = |root: File, disks: Vec<Block<Box<dyn BlockBackend>>>| MachineConfig {
            ram_bytes: GUEST_RAM_BYTES,
            vcpus: 1,
            initrd: None,
            extra_cmdline: String::from("init=/sbin/vivid-init"),
            console: ConsoleConfig {
                output_capacity: 64 * 1024,
                input_capacity: 4096,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: Some(file_disk(root, false)),
            output_capacity: 0,
            agent_channel: None,
            extra: ExtraDevices {
                disks,
                ..Default::default()
            },
        };
        let ro_disk = || file_disk(open_disk(&ro_path, false), true);
        let rw_disk = || file_disk(open_disk(&rw_path, true), false);

        let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
        let t0 = Instant::now();
        let mut machine = X86_64Machine::start(
            make_cfg(rootfs_file, vec![ro_disk(), rw_disk()]),
            &mut kernel,
        )
        .expect("X86_64Machine::start (extra disks snapshot)");
        if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + BOOT_DEADLINE) {
            guest_failure(machine, "guest did not print VIVID-FIXTURE-READY");
        }
        let deadline = Instant::now() + BOOT_DEADLINE;
        wait_prompt_after(&mut machine, b"VIVID-FIXTURE-READY", deadline, "boot");

        // The guest keeps `vdc` open on fd 4, one sector in, and has written sector 3.
        write_console_with_tail(
            &mut machine,
            b"exec 4</dev/vdc\n\
              S0=$(dd bs=512 count=1 <&4 2>/dev/null | head -n 1)\n\
              echo before-$((6*7)) | dd of=/dev/vdc bs=512 seek=3 2>/dev/null; W0=$?; sync\n\
              echo \"PR\"\"EP:S0=$S0:W0=$W0:END\"\n",
            deadline,
            "setup before the save",
        );
        let prep =
            wait_console_line_containing(&mut machine, "PREP:", ":END", deadline, "setup marker");
        wait_prompt_after(&mut machine, prep.as_bytes(), deadline, "PREP");
        assert_eq!(extract_field(&prep, "S0="), "host-rw-0");
        assert_eq!(extract_field(&prep, "W0="), "0");

        machine.pause().expect("pause");
        let state = machine.save_state().expect("save_state");
        let mut ram = Vec::new();
        machine.save_ram(&mut ram).expect("save_ram");
        assert_eq!(machine.stop(), MachineExit::Stopped);
        drop(machine);
        assert_eq!(disk_line(&rw_path, 3), "before-42\n");

        // A machine with another list of extra disks is not the one that was saved.
        let refused = |disks: Vec<Block<Box<dyn BlockBackend>>>, field: &'static str| {
            let cfg = make_cfg(open_disk(&root_path, true), disks);
            match X86_64Machine::restore(cfg, &state, &mut Cursor::new(&ram)) {
                Err(err) => assert_eq!(err, Error::SnapshotConfigMismatch { field }),
                Ok(_) => panic!("restore with a differing {field} was accepted"),
            }
        };
        refused(Vec::new(), "extra.disks");
        refused(vec![ro_disk()], "extra.disks");
        refused(vec![rw_disk(), ro_disk()], "extra.disks.sectors");
        refused(
            vec![file_disk(open_disk(&ro_path, true), false), rw_disk()],
            "extra.disks.read_only",
        );
        let small_queue = Block::new(
            Box::new(FileBlockBackend::new(open_disk(&rw_path, true)).expect("FileBlockBackend"))
                as Box<dyn BlockBackend>,
            false,
            128,
        )
        .expect("Block::new");
        refused(vec![ro_disk(), small_queue], "extra.disks.queue_size");

        // Each extra disk's saved transport is checked against the disk it is restored into,
        // before any RAM is read: with the two records exchanged, the writable disk is handed
        // the read-only feature it never offered.
        let mut pos = snapshot_section_bounds(&state)[3].0 + 7 + 4;
        let mut records = Vec::new();
        for _ in 0..4 {
            let len = u32::from_le_bytes(state[pos..pos + 4].try_into().expect("u32")) as usize;
            records.push(pos + 4..pos + 4 + len);
            pos += 4 + len;
        }
        assert_eq!(records[2].len(), records[3].len());
        let mut exchanged = state.clone();
        exchanged[records[2].clone()].copy_from_slice(&state[records[3].clone()]);
        exchanged[records[3].clone()].copy_from_slice(&state[records[2].clone()]);
        let cfg = make_cfg(open_disk(&root_path, true), vec![ro_disk(), rw_disk()]);
        let mut reader = CountingReader::new(&ram);
        match X86_64Machine::restore(cfg, &exchanged, &mut reader) {
            Err(Error::SnapshotMalformed(_)) => {}
            Err(err) => panic!("exchanged disk transports: unexpected error {err:?}"),
            Ok(_) => panic!("restore with exchanged disk transports was accepted"),
        }
        assert_eq!(reader.bytes_read, 0);

        let cfg = make_cfg(open_disk(&root_path, true), vec![ro_disk(), rw_disk()]);
        let mut machine = X86_64Machine::restore(cfg, &state, &mut Cursor::new(&ram))
            .expect("restore with the saved disks")
            .start()
            .expect("start the restored machine");

        // The open file is still one sector in, the read-only disk answers a read it has not
        // served before, and a write to the writable disk reaches its file.
        let deadline = Instant::now() + BOOT_DEADLINE;
        write_console_with_tail(
            &mut machine,
            b"S1=$(dd bs=512 count=1 <&4 2>/dev/null | head -n 1)\n\
              R=$(dd if=/dev/vdb bs=512 skip=2000 count=1 2>/dev/null | head -n 1)\n\
              echo after-$((6*7)) | dd of=/dev/vdc bs=512 seek=5 2>/dev/null; W1=$?; sync\n\
              echo \"CH\"\"K:S1=$S1:R=$R:W1=$W1:END\"\n",
            deadline,
            "checks after the restore",
        );
        let chk =
            wait_console_line_containing(&mut machine, "CHK:", ":END", deadline, "check marker");
        assert_eq!(extract_field(&chk, "S1="), "host-rw-1");
        assert_eq!(extract_field(&chk, "R="), "host-ro-2000");
        assert_eq!(extract_field(&chk, "W1="), "0");
        assert_eq!(machine.stop(), MachineExit::Stopped);
        drop(machine);
        assert_eq!(disk_line(&rw_path, 3), "before-42\n");
        assert_eq!(disk_line(&rw_path, 5), "after-42\n");
    }

    pub(super) fn run_linux_console_input_runs_shell_commands_and_reboots() {
        if !kvm_available() {
            return;
        }
        let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
            return;
        };

        let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, "console-input");
        let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
        let block =
            Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
        let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");

        let t0 = Instant::now();
        let mut machine = X86_64Machine::start(
            MachineConfig {
                ram_bytes: GUEST_RAM_BYTES,
                vcpus: 1,
                initrd: None,
                extra_cmdline: String::from("init=/sbin/vivid-init"),
                console: ConsoleConfig {
                    output_capacity: 64 * 1024,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(block),
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut kernel,
        )
        .expect("X86_64Machine::start (console input)");

        let ready_deadline = t0 + BOOT_DEADLINE;
        if !machine.wait_console(b"VIVID-FIXTURE-READY", ready_deadline) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let exit = machine.stop();
            panic!(
                "guest did not print VIVID-FIXTURE-READY within {BOOT_DEADLINE:?} \
                 (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}"
            );
        }

        let cmd_deadline = Instant::now() + BOOT_DEADLINE;
        if !wait_console_after(&machine, b"VIVID-FIXTURE-READY", b"# ", cmd_deadline) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let exit = machine.stop();
            panic!(
                "guest shell prompt did not appear after VIVID-FIXTURE-READY \
                 (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}"
            );
        }

        write_all_console_input(&machine, b"echo vivid-$((6*7))\n", cmd_deadline);
        if !machine.wait_console(b"vivid-42", cmd_deadline) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let exit = machine.stop();
            panic!(
                "first shell command did not produce vivid-42 \
                 (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}"
            );
        }

        write_all_console_input(&machine, b"echo sum-$((100+234))\n", cmd_deadline);
        if !machine.wait_console(b"sum-334", cmd_deadline) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let exit = machine.stop();
            panic!(
                "second shell command did not produce sum-334 \
                 (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}"
            );
        }

        let reset_deadline = Instant::now() + RESET_DEADLINE;
        write_all_console_input(&machine, b"reboot -f\n", reset_deadline);
        let exit = machine.wait_exit(reset_deadline);
        if exit != Some(MachineExit::Reset) {
            let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
            let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
            let _ = machine.stop();
            panic!(
                "shell reboot -f did not produce MachineExit::Reset \
                 (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}"
            );
        }

        let counters = machine.exit_counters();
        assert_eq!(
            counters.queue_notify_exits, 0,
            "Linux console input session must have zero QueueNotify vCPU exits (counters={counters:?})"
        );
        assert!(
            counters.mmio_exits > 0,
            "Linux console input session must have non-zero MMIO exits (counters={counters:?})"
        );
        assert_eq!(machine.write_console_input(b"after-reset\n"), 0);
    }

    fn output_tail(bytes: &[u8]) -> String {
        const MAX_TAIL: usize = 4096;
        let start = bytes.len().saturating_sub(MAX_TAIL);
        String::from_utf8_lossy(&bytes[start..]).into_owned()
    }

    fn write_console_with_tail(
        machine: &mut X86_64Machine,
        bytes: &[u8],
        deadline: Instant,
        context: &str,
    ) {
        let mut sent = 0usize;
        while sent < bytes.len() {
            let n = machine.write_console_input(&bytes[sent..]);
            if n > 0 {
                sent += n;
            } else {
                if Instant::now() >= deadline {
                    let hvc = output_tail(&machine.console_output().snapshot());
                    let ser = output_tail(&machine.serial_output().snapshot());
                    let exit = machine.stop();
                    panic!(
                        "timed out queuing console input for {context} after {sent}/{} bytes \
                         (exit={exit:?})\n--- hvc0 tail ---\n{hvc}\n--- ttyS0 tail ---\n{ser}",
                        bytes.len()
                    );
                }
                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    fn wait_console_line_containing(
        machine: &mut X86_64Machine,
        prefix: &str,
        suffix: &str,
        deadline: Instant,
        context: &str,
    ) -> String {
        let out = machine.console_output();
        loop {
            let snap = out.snapshot();
            let text = String::from_utf8_lossy(&snap);
            for raw_line in text.split('\n') {
                let line = raw_line.trim_end_matches('\r');
                if let Some(start) = line.find(prefix) {
                    let rest = &line[start..];
                    if let Some(end) = rest.find(suffix) {
                        return rest[..end + suffix.len()].to_owned();
                    }
                }
            }
            if Instant::now() >= deadline {
                let hvc = output_tail(&snap);
                let ser = output_tail(&machine.serial_output().snapshot());
                let exit = machine.stop();
                panic!(
                    "timed out waiting for {context} (exit={exit:?})\n--- hvc0 tail ---\n{hvc}\n--- ttyS0 tail ---\n{ser}"
                );
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_prompt_after(
        machine: &mut X86_64Machine,
        marker: &[u8],
        deadline: Instant,
        context: &str,
    ) {
        if !wait_console_after(machine, marker, b"# ", deadline) {
            let hvc = output_tail(&machine.console_output().snapshot());
            let ser = output_tail(&machine.serial_output().snapshot());
            let exit = machine.stop();
            panic!(
                "timed out waiting for shell prompt after {context} \
                 (exit={exit:?})\n--- hvc0 tail ---\n{hvc}\n--- ttyS0 tail ---\n{ser}"
            );
        }
    }

    fn parse_uptime_cs(s: &str) -> u64 {
        let (sec, frac) = s
            .split_once('.')
            .unwrap_or_else(|| panic!("expected decimal uptime, got {s:?}"));
        let secs: u64 = sec
            .parse()
            .unwrap_or_else(|e| panic!("bad uptime seconds in {s:?}: {e}"));
        let cs: u64 = frac
            .parse()
            .unwrap_or_else(|e| panic!("bad uptime centiseconds in {s:?}: {e}"));
        assert!(frac.len() == 2, "expected 2 fractional digits in {s:?}");
        secs * 100 + cs
    }

    fn extract_field<'a>(line: &'a str, key: &str) -> &'a str {
        for part in line.split(':') {
            if let Some(val) = part.strip_prefix(key) {
                return val;
            }
        }
        panic!("missing field {key:?} in line {line:?}");
    }

    pub(super) fn run_snapshot_and_restore_keep_guest_memory_and_an_open_file_offset() {
        const DOWNTIME: Duration = Duration::from_secs(2);
        const MAX_RESTORE_OVERHEAD_CS: u64 = 150;

        if !kvm_available() {
            return;
        }
        let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
            return;
        };

        let (tmp, rootfs_file) = copy_rootfs(&rootfs_path, "linux-snapshot");
        let disk_path = tmp.path().join("rootfs.ext4");
        let ram_path = tmp.path().join("ram.bin");

        let make_cfg = |disk_file: File| {
            let backend = FileBlockBackend::new(disk_file).expect("FileBlockBackend::new");
            let block = Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256)
                .expect("Block::new");
            MachineConfig {
                ram_bytes: GUEST_RAM_BYTES,
                vcpus: 1,
                initrd: None,
                extra_cmdline: String::from("init=/sbin/vivid-init"),
                console: ConsoleConfig {
                    output_capacity: 64 * 1024,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(block),
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            }
        };

        let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
        let t0 = Instant::now();
        let mut machine = X86_64Machine::start(make_cfg(rootfs_file), &mut kernel)
            .expect("X86_64Machine::start (linux snapshot)");

        let ready_deadline = t0 + BOOT_DEADLINE;
        if !machine.wait_console(b"VIVID-FIXTURE-READY", ready_deadline) {
            let hvc = output_tail(&machine.console_output().snapshot());
            let ser = output_tail(&machine.serial_output().snapshot());
            let exit = machine.stop();
            panic!(
                "guest did not print VIVID-FIXTURE-READY within {BOOT_DEADLINE:?} \
                 (exit={exit:?})\n--- hvc0 tail ---\n{hvc}\n--- ttyS0 tail ---\n{ser}"
            );
        }
        let cmd_deadline = Instant::now() + BOOT_DEADLINE;
        wait_prompt_after(&mut machine, b"VIVID-FIXTURE-READY", cmd_deadline, "boot");

        // Store a value in shell memory, open a 36-byte file on fd 3, read its first 12 bytes
        // via a child `dd` so offset 12 lives in the kernel open file description, and capture
        // the pre-snapshot uptime. A guest without `kvm-clock` runs on `tsc-early` until Linux has
        // refined the TSC frequency, about a second into boot; the guest waits that one state out.
        // Any other name is where it stays, and the assertion on `cs0` reports it.
        write_console_with_tail(
            &mut machine,
            b"MEM_VAL=vivid_mem_7391_keep\n\
              echo -n PART1-ALPHA_PART2-BRAVO_PART3-CHARLI > /tmp/fd3.txt\n\
              exec 3</tmp/fd3.txt\n\
              P1=$(dd bs=1 count=12 <&3 2>/dev/null)\n\
              N=0\n\
              while [ $N -lt 10 ] \
              && read -r CS < /sys/devices/system/clocksource/clocksource0/current_clocksource \
              && [ \"$CS\" = tsc-early ]; do sleep 1; N=$((N+1)); done\n\
              read -r UP0 _ < /proc/uptime\n\
              CS0=$(cat /sys/devices/system/clocksource/clocksource0/current_clocksource)\n\
              echo \"PR\"\"EP:P1=$P1:UP0=$UP0:CS0=$CS0:END\"\n",
            cmd_deadline,
            "initial shell setup",
        );
        let prep_line = wait_console_line_containing(
            &mut machine,
            "PREP:",
            ":END",
            cmd_deadline,
            "initial shell setup marker",
        );
        wait_prompt_after(&mut machine, prep_line.as_bytes(), cmd_deadline, "PREP");
        assert_eq!(extract_field(&prep_line, "P1="), "PART1-ALPHA_");
        let up0_cs = parse_uptime_cs(extract_field(&prep_line, "UP0="));
        let cs0 = extract_field(&prep_line, "CS0=").to_owned();
        assert!(
            cs0 == "tsc" || cs0 == "kvm-clock",
            "unexpected clocksource before the first save: {cs0:?}"
        );

        let save_and_restore = |mut m: X86_64Machine, tag: &str| -> X86_64Machine {
            m.pause().unwrap_or_else(|e| panic!("pause ({tag}): {e:?}"));
            let state = m
                .save_state()
                .unwrap_or_else(|e| panic!("save_state ({tag}): {e:?}"));
            let mut ram_file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .read(true)
                .write(true)
                .open(&ram_path)
                .expect("create ram snapshot file");
            m.save_ram(&mut ram_file)
                .unwrap_or_else(|e| panic!("save_ram ({tag}): {e:?}"));
            ram_file.flush().expect("flush ram snapshot file");
            assert_eq!(
                ram_file.metadata().expect("ram metadata").len(),
                GUEST_RAM_BYTES,
                "saved RAM file size mismatch ({tag})"
            );
            assert_eq!(m.stop(), MachineExit::Stopped);
            drop(m);

            thread::sleep(DOWNTIME);

            ram_file
                .seek(SeekFrom::Start(0))
                .expect("rewind ram snapshot file");
            let disk_file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&disk_path)
                .expect("reopen rootfs copy");
            X86_64Machine::restore(make_cfg(disk_file), &state, &mut ram_file)
                .unwrap_or_else(|e| panic!("restore ({tag}): {e:?}"))
                .start()
                .unwrap_or_else(|e| panic!("start restored ({tag}): {e:?}"))
        };

        // First save and restore cycle.
        let mut machine = save_and_restore(machine, "restore-1");

        let r1_deadline = Instant::now() + BOOT_DEADLINE;
        write_console_with_tail(
            &mut machine,
            b"read -r U1I _ < /proc/uptime\n\
              P2=$(dd bs=1 count=12 <&3 2>/dev/null)\n\
              echo disk-check-1 > /persist_snap1.txt && sync\n\
              D1=$(cat /persist_snap1.txt)\n\
              read -r U1A _ < /proc/uptime\n\
              sleep 1\n\
              read -r U1B _ < /proc/uptime\n\
              MEM_VAL2=second_round_8426\n\
              echo \"CH\"\"K1:V=$MEM_VAL:F=$P2:U1I=$U1I:U1A=$U1A:U1B=$U1B:D1=$D1:END\"\n",
            r1_deadline,
            "restore 1 checks",
        );
        let chk1 = wait_console_line_containing(
            &mut machine,
            "CHK1:",
            ":END",
            r1_deadline,
            "first restore check marker",
        );
        wait_prompt_after(&mut machine, chk1.as_bytes(), r1_deadline, "CHK1");
        assert_eq!(extract_field(&chk1, "V="), "vivid_mem_7391_keep");
        assert_eq!(extract_field(&chk1, "F="), "PART2-BRAVO_");
        let u1i_cs = parse_uptime_cs(extract_field(&chk1, "U1I="));
        let u1a_cs = parse_uptime_cs(extract_field(&chk1, "U1A="));
        let u1b_cs = parse_uptime_cs(extract_field(&chk1, "U1B="));
        assert_eq!(extract_field(&chk1, "D1="), "disk-check-1");
        assert!(
            u1i_cs >= up0_cs,
            "uptime went backwards across restore 1: {u1i_cs} < {up0_cs}"
        );
        assert!(
            u1i_cs - up0_cs < MAX_RESTORE_OVERHEAD_CS,
            "uptime jumped by downtime across restore 1: up0={up0_cs} u1i={u1i_cs}"
        );
        assert!(
            u1a_cs >= u1i_cs,
            "uptime went backwards after restore 1: {u1a_cs} < {u1i_cs}"
        );
        assert!(
            u1b_cs >= u1a_cs + 80 && u1b_cs <= u1a_cs + 300,
            "sleep 1 after restore 1 had unexpected delta: u1a={u1a_cs} u1b={u1b_cs}"
        );

        // Second save and restore cycle on the already-restored machine.
        let mut machine = save_and_restore(machine, "restore-2");

        let r2_deadline = Instant::now() + BOOT_DEADLINE;
        write_console_with_tail(
            &mut machine,
            b"read -r U2I _ < /proc/uptime\n\
              P3=$(dd bs=1 count=12 <&3 2>/dev/null)\n\
              echo disk-check-2 > /persist_snap2.txt && sync\n\
              D1=$(cat /persist_snap1.txt)\n\
              D2=$(cat /persist_snap2.txt)\n\
              read -r U2A _ < /proc/uptime\n\
              sleep 1\n\
              read -r U2B _ < /proc/uptime\n\
              CS2=$(cat /sys/devices/system/clocksource/clocksource0/current_clocksource)\n\
              W=$(dmesg | grep -ciE 'marking .*unstable|soft lockup|hard lockup|rcu_.*stall|(^|[^a-z])BUG:|Call Trace:')\n\
              echo \"CH\"\"K2:V=$MEM_VAL:V2=$MEM_VAL2:F=$P3:U2I=$U2I:U2A=$U2A:U2B=$U2B:D1=$D1:D2=$D2:CS2=$CS2:W=$W:END\"\n",
            r2_deadline,
            "restore 2 checks",
        );
        let chk2 = wait_console_line_containing(
            &mut machine,
            "CHK2:",
            ":END",
            r2_deadline,
            "second restore check marker",
        );
        wait_prompt_after(&mut machine, chk2.as_bytes(), r2_deadline, "CHK2");
        assert_eq!(extract_field(&chk2, "V="), "vivid_mem_7391_keep");
        assert_eq!(extract_field(&chk2, "V2="), "second_round_8426");
        assert_eq!(extract_field(&chk2, "F="), "PART3-CHARLI");
        let u2i_cs = parse_uptime_cs(extract_field(&chk2, "U2I="));
        let u2a_cs = parse_uptime_cs(extract_field(&chk2, "U2A="));
        let u2b_cs = parse_uptime_cs(extract_field(&chk2, "U2B="));
        assert_eq!(extract_field(&chk2, "D1="), "disk-check-1");
        assert_eq!(extract_field(&chk2, "D2="), "disk-check-2");
        let cs2 = extract_field(&chk2, "CS2=");
        assert_eq!(cs2, cs0, "clocksource changed across the restores: {chk2}");
        assert_eq!(
            extract_field(&chk2, "W="),
            "0",
            "kernel logged clock/lockup/BUG warning across restore: {chk2}"
        );
        assert!(
            u2i_cs >= u1b_cs,
            "uptime went backwards across restore 2: {u2i_cs} < {u1b_cs}"
        );
        assert!(
            u2i_cs - u1b_cs < MAX_RESTORE_OVERHEAD_CS,
            "uptime jumped by downtime across restore 2: u1b={u1b_cs} u2i={u2i_cs}"
        );
        assert!(
            u2a_cs >= u2i_cs,
            "uptime went backwards after restore 2: {u2a_cs} < {u2i_cs}"
        );
        assert!(
            u2b_cs >= u2a_cs + 80 && u2b_cs <= u2a_cs + 300,
            "sleep 1 after restore 2 had unexpected delta: u2a={u2a_cs} u2b={u2b_cs}"
        );

        let reset_deadline = Instant::now() + RESET_DEADLINE;
        write_console_with_tail(&mut machine, b"reboot -f\n", reset_deadline, "reboot -f");
        let exit = machine.wait_exit(reset_deadline);
        if exit != Some(MachineExit::Reset) {
            let hvc = output_tail(&machine.console_output().snapshot());
            let ser = output_tail(&machine.serial_output().snapshot());
            let _ = machine.stop();
            panic!(
                "restored guest reboot -f did not produce MachineExit::Reset \
                 (exit={exit:?})\n--- hvc0 tail ---\n{hvc}\n--- ttyS0 tail ---\n{ser}"
            );
        }

        let counters = machine.exit_counters();
        assert_eq!(
            counters.queue_notify_exits, 0,
            "restored Linux session must have zero QueueNotify vCPU exits (counters={counters:?})"
        );
        assert!(
            counters.mmio_exits > 0,
            "restored Linux session must have non-zero MMIO exits (counters={counters:?})"
        );
    }

    struct SliceBlockBackend {
        disk: Arc<Vec<u8>>,
    }

    impl BlockBackend for SliceBlockBackend {
        fn len(&self) -> u64 {
            self.disk.len() as u64
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            let start = usize::try_from(offset)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
            let end = start
                .checked_add(buf.len())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "range overflow"))?;
            let src = self
                .disk
                .get(start..end)
                .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "short disk"))?;
            buf.copy_from_slice(src);
            Ok(())
        }

        fn write_at(&self, _offset: u64, _buf: &[u8]) -> io::Result<()> {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "read-only disk",
            ))
        }

        fn flush(&self) -> io::Result<()> {
            Ok(())
        }
    }

    struct CountingReader<'a> {
        inner: Cursor<&'a [u8]>,
        bytes_read: usize,
    }

    impl<'a> CountingReader<'a> {
        fn new(bytes: &'a [u8]) -> Self {
            Self {
                inner: Cursor::new(bytes),
                bytes_read: 0,
            }
        }
    }

    impl io::Read for CountingReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.bytes_read += n;
            Ok(n)
        }
    }

    fn snapshot_section_bounds(blob: &[u8]) -> [(usize, usize); 5] {
        assert!(blob.len() >= 44, "snapshot header too short");
        let mut pos = 44usize;
        let mut bounds = [(0usize, 0usize); 5];
        for slot in &mut bounds {
            let len = u32::from_le_bytes(blob[pos..pos + 4].try_into().expect("u32")) as usize;
            let start = pos + 4;
            let end = start + len;
            assert!(end <= blob.len(), "section exceeds snapshot blob");
            *slot = (start, end);
            pos = end;
        }
        assert_eq!(pos, blob.len(), "snapshot has unexpected trailing bytes");
        bounds
    }

    fn read_self_rss_bytes() -> u64 {
        let statm = fs::read_to_string("/proc/self/statm").expect("read /proc/self/statm");
        let rss_pages: u64 = statm
            .split_whitespace()
            .nth(1)
            .expect("statm rss field")
            .parse()
            .expect("parse statm rss");
        rss_pages * 4096
    }

    fn make_pattern_disk(num_sectors: usize) -> Vec<u8> {
        let mut disk = vec![0u8; num_sectors * 512];
        for sec in 0..num_sectors {
            for b in 0..512 {
                disk[sec * 512 + b] = ((sec * 37 + b * 13 + 7) & 0xff) as u8;
            }
        }
        disk
    }

    fn sector_sum64(sector: &[u8]) -> u64 {
        assert_eq!(sector.len(), 512);
        let mut sum = 0u64;
        for chunk in sector.as_chunks::<8>().0 {
            sum = sum.wrapping_add(u64::from_le_bytes(*chunk));
        }
        sum
    }

    struct SnapshotRoundTripGuest {
        elf: Vec<u8>,
        disk: Arc<Vec<u8>>,
        sector_sums: Vec<u64>,
        bsp_counter_addr: u64,
        ap_counter_addr: u64,
        blk_irq_count_addr: u64,
        con_irq_count_addr: u64,
        blk_reads_done_addr: u64,
        pending_irq_armed_addr: u64,
    }

    fn emit_hex_nibbles(code: &mut Asm64, count: u64) {
        // Formats top `count` nibbles of `rcx` into `[rdi..]` using `r15 = HEX_LUT_ADDR`.
        code.mov_rdx_imm64(count);
        let loop_pos = code.pos();
        code.push(&[0x48, 0xc1, 0xc1, 0x04]); // rol rcx, 4
        code.push(&[0x48, 0x89, 0xcb]); // mov rbx, rcx
        code.push(&[0x48, 0x83, 0xe3, 0x0f]); // and rbx, 0x0f
        code.push(&[0x41, 0x8a, 0x04, 0x1f]); // mov al, [r15 + rbx]
        code.push(&[0x88, 0x07]); // mov [rdi], al
        code.push(&[0x48, 0xff, 0xc7]); // inc rdi
        code.push(&[0x48, 0xff, 0xca]); // dec rdx
        code.jne_back(loop_pos);
    }

    fn build_snapshot_round_trip_guest_elf(
        con_base: u64,
        con_irq_line: u32,
        blk_base: u64,
        blk_irq_line: u32,
        num_sectors: usize,
    ) -> SnapshotRoundTripGuest {
        assert!(num_sectors.is_power_of_two() && num_sectors <= 32);
        let sector_mask = (num_sectors - 1) as u8;

        const Q_SIZE: u16 = 16;
        const BLK_IRQ_VECTOR: u8 = 0x40;
        const CON_IRQ_VECTOR: u8 = 0x41;

        const AP_CODE_ADDR: u64 = 0x1_0000;
        const AP_COUNTER_ADDR: u64 = AP_CODE_ADDR + 0x10;

        const SEG_BASE: u64 = 0x20_0000;
        const SEG_LEN: usize = 0x1_4000;
        const CODE_OFF: usize = 0x0000;
        const BLK_ISR_OFF: usize = 0x1000;
        const CON_ISR_OFF: usize = 0x1800;
        const PML4_OFF: usize = 0x2000;
        const PDPT_OFF: usize = 0x3000;
        const PD0_OFF: usize = 0x4000;
        const PD3_OFF: usize = 0x5000;
        const IDT_OFF: usize = 0x6000;
        const DATA_OFF: usize = 0x7000;
        const BLK_DESC_OFF: usize = 0x8000;
        const BLK_AVAIL_OFF: usize = 0x9000;
        const BLK_USED_OFF: usize = 0xa000;
        const CON_RX_DESC_OFF: usize = 0xb000;
        const CON_RX_AVAIL_OFF: usize = 0xc000;
        const CON_RX_USED_OFF: usize = 0xd000;
        const CON_TX_DESC_OFF: usize = 0xe000;
        const CON_TX_AVAIL_OFF: usize = 0xf000;
        const CON_TX_USED_OFF: usize = 0x1_0000;
        const BLK_DATA_OFF: usize = 0x1_1000;

        const CODE_ADDR: u64 = SEG_BASE + CODE_OFF as u64;
        const BLK_ISR_ADDR: u64 = SEG_BASE + BLK_ISR_OFF as u64;
        const CON_ISR_ADDR: u64 = SEG_BASE + CON_ISR_OFF as u64;
        const PML4_ADDR: u64 = SEG_BASE + PML4_OFF as u64;
        const IDT_ADDR: u64 = SEG_BASE + IDT_OFF as u64;
        const IDTR_ADDR: u64 = SEG_BASE + DATA_OFF as u64;
        const BSP_COUNTER_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x10;
        const BLK_IRQ_COUNT_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x18;
        const CON_IRQ_COUNT_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x20;
        const BLK_READS_DONE_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x28;
        const PENDING_IRQ_ARMED_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x30;
        const SEQ_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x38;
        const HEX_LUT_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x40;
        const CON_TX_BUF_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x50;
        const CON_RX_BUF_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x60;
        const BLK_HDR_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x80;
        const BLK_STATUS_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x90;
        const EXPECTED_SUMS_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x100;

        const BLK_DESC_ADDR: u64 = SEG_BASE + BLK_DESC_OFF as u64;
        const BLK_AVAIL_ADDR: u64 = SEG_BASE + BLK_AVAIL_OFF as u64;
        const BLK_USED_ADDR: u64 = SEG_BASE + BLK_USED_OFF as u64;
        const CON_RX_DESC_ADDR: u64 = SEG_BASE + CON_RX_DESC_OFF as u64;
        const CON_RX_AVAIL_ADDR: u64 = SEG_BASE + CON_RX_AVAIL_OFF as u64;
        const CON_RX_USED_ADDR: u64 = SEG_BASE + CON_RX_USED_OFF as u64;
        const CON_TX_DESC_ADDR: u64 = SEG_BASE + CON_TX_DESC_OFF as u64;
        const CON_TX_AVAIL_ADDR: u64 = SEG_BASE + CON_TX_AVAIL_OFF as u64;
        const CON_TX_USED_ADDR: u64 = SEG_BASE + CON_TX_USED_OFF as u64;
        const BLK_DATA_ADDR: u64 = SEG_BASE + BLK_DATA_OFF as u64;

        let lapic_base = u64::from(LAPIC_ADDR);
        let ioapic_base = u64::from(IOAPIC_ADDR);
        let disk = make_pattern_disk(num_sectors);
        let sector_sums: Vec<u64> = (0..num_sectors)
            .map(|s| sector_sum64(&disk[s * 512..(s + 1) * 512]))
            .collect();

        let mut seg = vec![0u8; SEG_LEN];
        init_identity_page_tables(&mut seg, PML4_OFF, PDPT_OFF, PD0_OFF, PD3_OFF, SEG_BASE);
        install_idt_gate(
            &mut seg,
            IDT_OFF,
            DATA_OFF,
            IDT_ADDR,
            BLK_IRQ_VECTOR,
            BLK_ISR_ADDR,
        );
        install_idt_gate(
            &mut seg,
            IDT_OFF,
            DATA_OFF,
            IDT_ADDR,
            CON_IRQ_VECTOR,
            CON_ISR_ADDR,
        );

        seg[DATA_OFF + 0x40..DATA_OFF + 0x50].copy_from_slice(b"0123456789abcdef");
        for (i, &sum) in sector_sums.iter().enumerate() {
            let off = DATA_OFF + 0x100 + i * 8;
            seg[off..off + 8].copy_from_slice(&sum.to_le_bytes());
        }

        // Static block descriptor chain 0 -> 1 -> 2.
        write_vq_desc(
            &mut seg,
            BLK_DESC_OFF,
            0,
            BLK_HDR_ADDR,
            16,
            VIRTQ_DESC_F_NEXT,
            1,
        );
        write_vq_desc(
            &mut seg,
            BLK_DESC_OFF,
            1,
            BLK_DATA_ADDR,
            512,
            VIRTQ_DESC_F_WRITE | VIRTQ_DESC_F_NEXT,
            2,
        );
        write_vq_desc(
            &mut seg,
            BLK_DESC_OFF,
            2,
            BLK_STATUS_ADDR,
            1,
            VIRTQ_DESC_F_WRITE,
            0,
        );
        seg[DATA_OFF + 0x80..DATA_OFF + 0x90].copy_from_slice(&encode_blk_hdr(VIRTIO_BLK_T_IN, 0));
        seg[DATA_OFF + 0x90] = 0xff;
        // Pre-populate block avail slot 0 for Phase 1 probe read.
        seg[BLK_AVAIL_OFF + 4..BLK_AVAIL_OFF + 6].copy_from_slice(&0u16.to_le_bytes());
        seg[BLK_AVAIL_OFF + 2..BLK_AVAIL_OFF + 4].copy_from_slice(&1u16.to_le_bytes());

        // Static console RX descriptor 0 (pre-posted in RX avail ring) and TX descriptor 0 (16B).
        write_vq_desc(
            &mut seg,
            CON_RX_DESC_OFF,
            0,
            CON_RX_BUF_ADDR,
            16,
            VIRTQ_DESC_F_WRITE,
            0,
        );
        seg[CON_RX_AVAIL_OFF + 4..CON_RX_AVAIL_OFF + 6].copy_from_slice(&0u16.to_le_bytes());
        seg[CON_RX_AVAIL_OFF + 2..CON_RX_AVAIL_OFF + 4].copy_from_slice(&1u16.to_le_bytes());

        write_vq_desc(&mut seg, CON_TX_DESC_OFF, 0, CON_TX_BUF_ADDR, 16, 0, 0);

        // Block ISR (vector 0x40): ACK virtio-blk IRQ, increment BLK_IRQ_COUNT_ADDR, LAPIC EOI.
        let mut blk_isr = Asm64::new();
        blk_isr.push(&[0x50, 0x51, 0x52]); // push rax; push rcx; push rdx
        blk_isr.mov_rcx_imm64(blk_base);
        blk_isr.mov_eax_m32_rcx_disp(REG_INTERRUPT_STATUS as u32);
        blk_isr.mov_m32_rcx_disp_eax(REG_INTERRUPT_ACK as u32);
        blk_isr.mov_rdx_imm64(BLK_IRQ_COUNT_ADDR);
        blk_isr.inc_m64_rdx();
        blk_isr.mov_rax_imm64(lapic_base);
        blk_isr.mov_m32_rax_disp_imm32(0xb0, 0);
        blk_isr.push(&[0x5a, 0x59, 0x58, 0x48, 0xcf]); // pop rdx; pop rcx; pop rax; iretq
        assert!(blk_isr.0.len() <= 0x800);
        seg[BLK_ISR_OFF..BLK_ISR_OFF + blk_isr.0.len()].copy_from_slice(&blk_isr.0);

        // Console ISR (vector 0x41): ACK virtio-console IRQ, increment CON_IRQ_COUNT_ADDR, EOI.
        let mut con_isr = Asm64::new();
        con_isr.push(&[0x50, 0x51, 0x52]);
        con_isr.mov_rcx_imm64(con_base);
        con_isr.mov_eax_m32_rcx_disp(REG_INTERRUPT_STATUS as u32);
        con_isr.mov_m32_rcx_disp_eax(REG_INTERRUPT_ACK as u32);
        con_isr.mov_rdx_imm64(CON_IRQ_COUNT_ADDR);
        con_isr.inc_m64_rdx();
        con_isr.mov_rax_imm64(lapic_base);
        con_isr.mov_m32_rax_disp_imm32(0xb0, 0);
        con_isr.push(&[0x5a, 0x59, 0x58, 0x48, 0xcf]);
        assert!(con_isr.0.len() <= 0x800);
        seg[CON_ISR_OFF..CON_ISR_OFF + con_isr.0.len()].copy_from_slice(&con_isr.0);

        // BSP main code.
        let mut code = Asm64::new();
        code.emit_apic_and_ioapic_setup(
            PML4_ADDR,
            IDTR_ADDR,
            lapic_base,
            ioapic_base,
            blk_irq_line,
            BLK_IRQ_VECTOR,
        );
        // Also route console GSI in IOAPIC to CON_IRQ_VECTOR on APIC ID 0.
        let con_redtbl_lo = 0x10 + 2 * con_irq_line;
        let con_redtbl_hi = con_redtbl_lo + 1;
        code.mov_rax_imm64(ioapic_base);
        code.mov_m32_rax_disp_imm32(0x00, con_redtbl_hi);
        code.mov_m32_rax_disp_imm32(0x10, 0);
        code.mov_m32_rax_disp_imm32(0x00, con_redtbl_lo);
        code.mov_m32_rax_disp_imm32(0x10, u32::from(CON_IRQ_VECTOR));

        // Program non-default 8250 registers so serial state is exercised in snapshots.
        for (port, val) in [
            (0x3fbu16, 0x83u8),
            (0x3f8, 0x05),
            (0x3f9, 0x01),
            (0x3fb, 0x03),
            (0x3fa, 0x01),
            (0x3fc, 0x03),
            (0x3ff, 0x5a),
        ] {
            code.mov_dx_imm16(port);
            code.mov_al_imm8(val);
            code.out_dx_al();
        }

        // Start AP (vCPU 1) counter loop.
        code.emit_start_ap1_counter(lapic_base, AP_CODE_ADDR);

        // Bring up virtio-blk (queue 0).
        code.emit_virtio_blk_bringup(
            blk_base,
            u32::from(Q_SIZE),
            BLK_DESC_ADDR,
            BLK_AVAIL_ADDR,
            BLK_USED_ADDR,
        );

        // Bring up virtio-console (queue 0 RX + queue 1 TX).
        code.mov_rax_imm64(con_base);
        code.mov_m32_rax_disp_imm32(REG_STATUS as u32, 0);
        code.mov_m32_rax_disp_imm32(REG_STATUS as u32, STATUS_ACKNOWLEDGE);
        code.mov_m32_rax_disp_imm32(REG_STATUS as u32, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
        code.mov_m32_rax_disp_imm32(REG_DRIVER_FEATURES_SEL as u32, 0);
        code.mov_m32_rax_disp_imm32(REG_DRIVER_FEATURES as u32, 0);
        code.mov_m32_rax_disp_imm32(REG_DRIVER_FEATURES_SEL as u32, 1);
        code.mov_m32_rax_disp_imm32(REG_DRIVER_FEATURES as u32, 1);
        code.mov_m32_rax_disp_imm32(
            REG_STATUS as u32,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        );
        code.mov_m32_rax_disp_imm32(REG_QUEUE_SEL as u32, 0);
        code.mov_m32_rax_disp_imm32(REG_QUEUE_NUM as u32, u32::from(Q_SIZE));
        code.mov_m32_rax_disp_imm32(REG_QUEUE_DESC_LOW as u32, CON_RX_DESC_ADDR as u32);
        code.mov_m32_rax_disp_imm32(REG_QUEUE_DESC_HIGH as u32, (CON_RX_DESC_ADDR >> 32) as u32);
        code.mov_m32_rax_disp_imm32(REG_QUEUE_DRIVER_LOW as u32, CON_RX_AVAIL_ADDR as u32);
        code.mov_m32_rax_disp_imm32(
            REG_QUEUE_DRIVER_HIGH as u32,
            (CON_RX_AVAIL_ADDR >> 32) as u32,
        );
        code.mov_m32_rax_disp_imm32(REG_QUEUE_DEVICE_LOW as u32, CON_RX_USED_ADDR as u32);
        code.mov_m32_rax_disp_imm32(
            REG_QUEUE_DEVICE_HIGH as u32,
            (CON_RX_USED_ADDR >> 32) as u32,
        );
        code.mov_m32_rax_disp_imm32(REG_QUEUE_READY as u32, 1);

        code.mov_m32_rax_disp_imm32(REG_QUEUE_SEL as u32, 1);
        code.mov_m32_rax_disp_imm32(REG_QUEUE_NUM as u32, u32::from(Q_SIZE));
        code.mov_m32_rax_disp_imm32(REG_QUEUE_DESC_LOW as u32, CON_TX_DESC_ADDR as u32);
        code.mov_m32_rax_disp_imm32(REG_QUEUE_DESC_HIGH as u32, (CON_TX_DESC_ADDR >> 32) as u32);
        code.mov_m32_rax_disp_imm32(REG_QUEUE_DRIVER_LOW as u32, CON_TX_AVAIL_ADDR as u32);
        code.mov_m32_rax_disp_imm32(
            REG_QUEUE_DRIVER_HIGH as u32,
            (CON_TX_AVAIL_ADDR >> 32) as u32,
        );
        code.mov_m32_rax_disp_imm32(REG_QUEUE_DEVICE_LOW as u32, CON_TX_USED_ADDR as u32);
        code.mov_m32_rax_disp_imm32(
            REG_QUEUE_DEVICE_HIGH as u32,
            (CON_TX_USED_ADDR >> 32) as u32,
        );
        code.mov_m32_rax_disp_imm32(REG_QUEUE_READY as u32, 1);
        code.mov_m32_rax_disp_imm32(
            REG_STATUS as u32,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        );
        code.mov_m32_rax_disp_imm32(REG_QUEUE_NOTIFY as u32, 0);

        // Phase 1 (with IF=0): complete 1 block read, wait until LAPIC IRR bit 0x40 is set, ACK
        // virtio-blk InterruptStatus so only LAPIC IRR holds the pending IRQ, signal host via
        // PENDING_IRQ_ARMED_ADDR=1, and wait for host console RX byte before executing `sti`.
        code.mov_rax_imm64(blk_base);
        code.mov_m32_rax_disp_imm32(REG_QUEUE_NOTIFY as u32, 0);
        let wait_probe_blk = code.pos();
        code.mov_rax_imm64(BSP_COUNTER_ADDR);
        code.inc_m64_rax();
        code.mov_rax_imm64(BLK_USED_ADDR + 2);
        code.cmp_m16_rax_imm8(1);
        code.jne_back(wait_probe_blk);

        // Wait for LAPIC IRR[0x220] bit 0 (vector 0x40) to latch while IF == 0.
        code.mov_rcx_imm64(lapic_base);
        let wait_irr = code.pos();
        code.mov_eax_m32_rcx_disp(0x220);
        code.test_al_imm8(1);
        code.je_back(wait_irr);

        // Clear virtio-blk InterruptStatus while vector 0x40 remains pending in LAPIC IRR.
        code.mov_rcx_imm64(blk_base);
        code.mov_eax_m32_rcx_disp(REG_INTERRUPT_STATUS as u32);
        code.mov_m32_rcx_disp_eax(REG_INTERRUPT_ACK as u32);

        code.mov_rdx_imm64(PENDING_IRQ_ARMED_ADDR);
        code.mov_m64_rdx_imm32(1);

        // Spin incrementing BSP_COUNTER until host sends console RX byte after restore.
        let wait_go = code.pos();
        code.mov_rax_imm64(BSP_COUNTER_ADDR);
        code.inc_m64_rax();
        code.mov_rax_imm64(CON_RX_USED_ADDR + 2);
        code.cmp_m16_rax_imm8(1);
        code.jne_back(wait_go);

        // Enable interrupts: pending vector 0x40 from before the pause delivers immediately.
        code.push(&[0xfb]); // sti

        // Wait for the block ISR to have run once before any new request can raise the vector
        // again, so that an interrupt lost across the save leaves the guest here.
        let wait_saved_irq = code.pos();
        code.mov_rax_imm64(BSP_COUNTER_ADDR);
        code.inc_m64_rax();
        code.mov_rax_imm64(BLK_IRQ_COUNT_ADDR);
        code.cmp_m16_rax_imm8(0);
        code.je_back(wait_saved_irq);

        // Phase 2: continuous loop (IF=1) reading sectors, verifying disk bytes, and writing
        // self-describing 16-byte console records `XXXXXXXX:SSCCCC\n`.
        code.push(&[0x4d, 0x31, 0xe4]); // xor r12, r12  (seq = 0)
        code.push(&[0x49, 0xbd]);
        code.push(&1u64.to_le_bytes()); // mov r13, 1    (blk_avail_idx = 1)
        code.push(&[0x49, 0xbe]);
        code.push(&0u64.to_le_bytes()); // mov r14, 0    (con_tx_avail_idx = 0)
        code.push(&[0x49, 0xbf]);
        code.push(&HEX_LUT_ADDR.to_le_bytes()); // mov r15, HEX_LUT_ADDR

        let main_loop = code.pos();
        code.mov_rax_imm64(BSP_COUNTER_ADDR);
        code.inc_m64_rax();

        // Prepare virtio-blk read header for sector = seq & sector_mask.
        code.mov_rdx_imm64(BLK_HDR_ADDR);
        code.mov_m64_rdx_imm32(VIRTIO_BLK_T_IN);
        code.push(&[0x4c, 0x89, 0xe3]); // mov rbx, r12
        code.push(&[0x48, 0x83, 0xe3, sector_mask]); // and rbx, sector_mask
        code.mov_rdx_imm64(BLK_HDR_ADDR + 8);
        code.push(&[0x48, 0x89, 0x1a]); // mov [rdx], rbx
        code.mov_rdx_imm64(BLK_STATUS_ADDR);
        code.push(&[0xc6, 0x02, 0xff]); // mov byte ptr [rdx], 0xff

        // Submit block read descriptor 0 at slot (r13 & 15), increment r13, notify block.
        code.push(&[0x4c, 0x89, 0xe8]); // mov rax, r13
        code.push(&[0x48, 0x83, 0xe0, 0x0f]); // and rax, 15
        code.shl_rax_imm8(1);
        code.mov_rcx_imm64(BLK_AVAIL_ADDR + 4);
        code.add_rcx_rax();
        code.push(&[0x66, 0xc7, 0x01, 0x00, 0x00]); // mov word ptr [rcx], 0
        code.push(&[0x49, 0xff, 0xc5]); // inc r13
        code.push(&[0x4c, 0x89, 0xe8]); // mov rax, r13
        code.mov_rdx_imm64(BLK_AVAIL_ADDR + 2);
        code.mov_m16_rdx_ax();
        code.mov_rax_imm64(blk_base);
        code.mov_m32_rax_disp_imm32(REG_QUEUE_NOTIFY as u32, 0);

        // Wait for BLK_USED_IDX == r13 while incrementing BSP_COUNTER.
        let wait_blk = code.pos();
        code.mov_rax_imm64(BSP_COUNTER_ADDR);
        code.inc_m64_rax();
        code.mov_rcx_imm64(BLK_USED_ADDR + 2);
        code.mov_ax_m16_rcx();
        code.push(&[0x66, 0x44, 0x39, 0xe8]); // cmp ax, r13w
        code.jne_back(wait_blk);

        // Verify BLK_STATUS == VIRTIO_BLK_S_OK (0); triple-fault on mismatch.
        code.mov_rax_imm64(BLK_STATUS_ADDR);
        code.cmp_m8_rax_imm8(VIRTIO_BLK_S_OK);
        let status_ok = code.je_placeholder();
        code.push(&[0x0f, 0x0b]); // ud2
        let after_status = code.pos();
        code.patch(status_ok, after_status);

        // Compute wrapping sum of the 64 u64 words in BLK_DATA_ADDR and verify against table.
        code.push(&[0x48, 0x31, 0xc0]); // xor rax, rax
        code.mov_rsi_imm64(BLK_DATA_ADDR);
        code.mov_rcx_imm64(64);
        let sum_loop = code.pos();
        code.push(&[0x48, 0x03, 0x06]); // add rax, [rsi]
        code.push(&[0x48, 0x83, 0xc6, 0x08]); // add rsi, 8
        code.dec_rcx();
        code.jne_back(sum_loop);

        code.push(&[0x4c, 0x89, 0xe3]); // mov rbx, r12
        code.push(&[0x48, 0x83, 0xe3, sector_mask]); // and rbx, sector_mask
        code.push(&[0x48, 0xc1, 0xe3, 0x03]); // shl rbx, 3
        code.mov_rdx_imm64(EXPECTED_SUMS_ADDR);
        code.push(&[0x48, 0x3b, 0x04, 0x1a]); // cmp rax, [rdx + rbx]
        let sum_ok = code.je_placeholder();
        code.push(&[0x0f, 0x0b]); // ud2
        let after_sum = code.pos();
        code.patch(sum_ok, after_sum);

        // Save sum64 in rbp and increment BLK_READS_DONE_ADDR.
        code.push(&[0x48, 0x89, 0xc5]); // mov rbp, rax
        code.mov_rdx_imm64(BLK_READS_DONE_ADDR);
        code.inc_m64_rdx();

        // Format `XXXXXXXX:SSCCCC\n` (16 bytes) into CON_TX_BUF_ADDR.
        code.push(&[0x48, 0xbf]);
        code.push(&CON_TX_BUF_ADDR.to_le_bytes()); // mov rdi, CON_TX_BUF_ADDR
        code.push(&[0x4c, 0x89, 0xe1]); // mov rcx, r12
        code.push(&[0x48, 0xc1, 0xe1, 0x20]); // shl rcx, 32
        emit_hex_nibbles(&mut code, 8);
        code.push(&[0xc6, 0x07, b':']); // mov byte ptr [rdi], ':'
        code.push(&[0x48, 0xff, 0xc7]); // inc rdi
        code.push(&[0x4c, 0x89, 0xe1]); // mov rcx, r12
        code.push(&[0x48, 0x83, 0xe1, sector_mask]); // and rcx, sector_mask
        code.push(&[0x48, 0xc1, 0xe1, 0x38]); // shl rcx, 56
        emit_hex_nibbles(&mut code, 2);
        code.push(&[0x48, 0x89, 0xe9]); // mov rcx, rbp
        code.push(&[0x48, 0xc1, 0xe1, 0x30]); // shl rcx, 48
        emit_hex_nibbles(&mut code, 4);
        code.push(&[0xc6, 0x07, b'\n']); // mov byte ptr [rdi], '\n'

        // Submit console TX descriptor 0 at slot (r14 & 15), increment r14, notify queue 1.
        code.push(&[0x4c, 0x89, 0xf0]); // mov rax, r14
        code.push(&[0x48, 0x83, 0xe0, 0x0f]); // and rax, 15
        code.shl_rax_imm8(1);
        code.mov_rcx_imm64(CON_TX_AVAIL_ADDR + 4);
        code.add_rcx_rax();
        code.push(&[0x66, 0xc7, 0x01, 0x00, 0x00]); // mov word ptr [rcx], 0
        code.push(&[0x49, 0xff, 0xc6]); // inc r14
        code.push(&[0x4c, 0x89, 0xf0]); // mov rax, r14
        code.mov_rdx_imm64(CON_TX_AVAIL_ADDR + 2);
        code.mov_m16_rdx_ax();
        code.mov_rax_imm64(con_base);
        code.mov_m32_rax_disp_imm32(REG_QUEUE_NOTIFY as u32, 1);

        // Wait for CON_TX_USED_IDX == r14 while incrementing BSP_COUNTER.
        let wait_con = code.pos();
        code.mov_rax_imm64(BSP_COUNTER_ADDR);
        code.inc_m64_rax();
        code.mov_rcx_imm64(CON_TX_USED_ADDR + 2);
        code.mov_ax_m16_rcx();
        code.push(&[0x66, 0x44, 0x39, 0xf0]); // cmp ax, r14w
        code.jne_back(wait_con);

        // seq += 1; SEQ_ADDR = seq; repeat forever.
        code.push(&[0x49, 0xff, 0xc4]); // inc r12
        code.mov_rdx_imm64(SEQ_ADDR);
        code.push(&[0x4c, 0x89, 0x22]); // mov [rdx], r12
        code.jmp_back(main_loop);

        assert!(code.0.len() <= 0x1000, "code size {}", code.0.len());
        seg[CODE_OFF..CODE_OFF + code.0.len()].copy_from_slice(&code.0);

        let elf = build_elf64(
            CODE_ADDR,
            &[ElfPhdrSpec {
                p_offset: 0x200,
                p_paddr: SEG_BASE,
                p_filesz: seg.len() as u64,
                p_memsz: seg.len() as u64,
            }],
            &[(0x200, &seg)],
        );

        SnapshotRoundTripGuest {
            elf,
            disk: Arc::new(disk),
            sector_sums,
            bsp_counter_addr: BSP_COUNTER_ADDR,
            ap_counter_addr: AP_COUNTER_ADDR,
            blk_irq_count_addr: BLK_IRQ_COUNT_ADDR,
            con_irq_count_addr: CON_IRQ_COUNT_ADDR,
            blk_reads_done_addr: BLK_READS_DONE_ADDR,
            pending_irq_armed_addr: PENDING_IRQ_ARMED_ADDR,
        }
    }

    fn make_block(
        disk: &Arc<Vec<u8>>,
        read_only: bool,
        queue_size: u16,
    ) -> Block<Box<dyn BlockBackend>> {
        Block::new(
            Box::new(SliceBlockBackend {
                disk: Arc::clone(disk),
            }) as Box<dyn BlockBackend>,
            read_only,
            queue_size,
        )
        .expect("Block::new")
    }

    fn spinner_config() -> MachineConfig {
        MachineConfig {
            ram_bytes: MIN_RAM_BYTES,
            vcpus: 2,
            initrd: None,
            extra_cmdline: String::new(),
            console: ConsoleConfig {
                output_capacity: 4096,
                input_capacity: 4096,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: None,
            output_capacity: 0,
            agent_channel: None,
            extra: Default::default(),
        }
    }

    #[test]
    fn mapped_device_limit_uses_the_built_and_saved_machine_views() {
        use sha2::Digest;

        if !kvm_available() {
            return;
        }
        let elf = build_two_vcpu_spinner_elf(0x20_5000, 0x1_0000);
        let config = |lens: &[u64], mut first_prepare: Option<MappedPrepare>| {
            let mut cfg = spinner_config();
            let device = |&len| {
                Mapped::Lazy(LazyMapped {
                    len,
                    missing: Some(vec![]),
                    prepare: first_prepare.take(),
                    resolve: Box::new(|_, _, _| unreachable!()),
                })
            };
            cfg.extra.mapped = lens.iter().map(device).collect();
            cfg
        };
        let saved = |lens: &[u64]| {
            let mut machine =
                X86_64Machine::start(config(lens, None), &mut Cursor::new(&elf)).unwrap();
            machine.pause().unwrap();
            let state = machine.save_state().unwrap();
            assert_eq!(machine.stop(), MachineExit::Stopped);
            state
        };
        // The state with EAX[7:0] of its view's CPUID.80000008H replaced, and the header's digest;
        // nothing when the view's extended range does not reach that leaf or lacks it.
        let with_bits = |state: &[u8], bits: u8| {
            let mut state = state.to_vec();
            let (view, end) = snapshot_section_bounds(&state)[4];
            let count = u32::from_le_bytes(state[view + 4..view + 8].try_into().unwrap()) as usize;
            let entries = state[view + 8..view + 8 + count * 28]
                .as_chunks_mut::<28>()
                .0;
            let word = |e: &[u8; 28], i: usize| u32::from_le_bytes(e[i..i + 4].try_into().unwrap());
            let reaches = entries
                .iter()
                .any(|e| word(e, 0) == 0x8000_0000 && word(e, 12) >= 0x8000_0008);
            let leaf = entries
                .iter_mut()
                .find(|e| word(e, 0) == 0x8000_0008)
                .filter(|_| reaches)?;
            leaf[12] = bits;
            let digest = sha2::Sha256::digest([&state[..8], &state[view..end]].concat());
            state[12..44].copy_from_slice(&digest);
            assert_eq!(X86_64::gpa_bits(&state[view..end]), Ok(bits));
            Some(state)
        };
        let restores = |state: &[u8], lens: &[u64]| {
            [
                X86_64Machine::restore_mapped(config(lens, None), state, &[]).err(),
                X86_64Machine::restore_partial(config(lens, None), state, &[(0, 0)], |_| {
                    Ok(|_, _| Ok(()))
                })
                .err(),
            ]
        };

        let ram_only = saved(&[]);
        let (view, end) = snapshot_section_bounds(&ram_only)[4];
        let bits = X86_64::gpa_bits(&ram_only[view..end]).unwrap();
        let limit = 1u64 << bits;
        let start = device_memory_start(MIN_RAM_BYTES).unwrap().raw();
        eprintln!("built Vivid machine maps {bits} guest physical address bits");
        let refused = Some(Error::Device(
            "a mapped file does not fit in the guest's address space",
        ));

        // Built view: the last of two devices crosses the limit, or the only one does when
        // nothing fits above RAM. Either way the first device's prepare callback must never run.
        let first_prepare: MappedPrepare = Box::new(|_| panic!("reserved the first device"));
        let crossing = if start < limit {
            vec![PMEM_ALIGN, limit - start]
        } else {
            vec![PMEM_ALIGN]
        };
        assert_eq!(
            X86_64Machine::build(
                config(&crossing, Some(first_prepare)),
                &mut Cursor::new(&elf)
            )
            .err(),
            refused,
        );

        // Saved view too narrow for RAM alone, with no device.
        let Some(narrow) = with_bits(&ram_only, 24) else {
            eprintln!(
                "the built view's width cannot be narrowed by its CPUID: saved cases not run"
            );
            return;
        };
        let ram_refused = Some(Error::RamSizeOverflow {
            bytes: MIN_RAM_BYTES,
        });
        assert_eq!(
            X86_64Machine::restore(config(&[], None), &narrow, &mut Cursor::new(&[])).err(),
            ram_refused
        );
        assert_eq!(restores(&narrow, &[]), [ram_refused; 2]);

        // Saved views narrower than the built one, from a machine whose two devices fit.
        let lens = [PMEM_ALIGN, 1 << 32];
        if start + PMEM_ALIGN + (1 << 32) > limit {
            eprintln!(
                "{bits} bits leave no room for 2 MiB and 4 GiB devices: saved device cases not run"
            );
            return;
        }
        let seed = saved(&lens);
        // At 33 bits only the last device crosses; at 32 bits both are outside.
        assert!(start + PMEM_ALIGN <= 1 << 33 && start + PMEM_ALIGN + (1 << 32) > 1 << 33);
        for bits in [33, 32] {
            let state = with_bits(&seed, bits).unwrap();
            assert_eq!(restores(&state, &lens), [refused; 2]);
        }
    }

    #[test]
    fn saved_machine_view_digest_matches_host_probe() {
        if !kvm_available() {
            return;
        }
        let elf = build_two_vcpu_spinner_elf(0x20_5000, 0x1_0000);
        // Two vCPUs and twice the RAM of the one-vCPU machine the probe builds.
        let config = MachineConfig {
            ram_bytes: 2 * MIN_RAM_BYTES,
            ..spinner_config()
        };
        let mut machine = X86_64Machine::start(config, &mut Cursor::new(elf)).unwrap();
        machine.pause().unwrap();
        let state = machine.save_state().unwrap();
        assert_eq!(machine.stop(), MachineExit::Stopped);
        assert_eq!(&state[12..44], rvisor_vivid::monitor::probe_kvm().unwrap());
    }

    #[test]
    fn restore_checks_machine_view_before_ram_and_restores_tsc_frequency() {
        use rvisor_kernel_platform::kvm::machine::MachineMismatch;
        use sha2::Digest;

        if query_irq_line(0).is_none() {
            return;
        }
        let elf = build_two_vcpu_spinner_elf(0x20_5000, 0x1_0000);
        let mut machine = X86_64Machine::start(spinner_config(), &mut Cursor::new(elf)).unwrap();
        machine.pause().unwrap();
        let state = machine.save_state().unwrap();
        let mut ram = Vec::new();
        machine.save_ram(&mut ram).unwrap();
        assert_eq!(machine.stop(), MachineExit::Stopped);
        drop(machine);

        let sections = snapshot_section_bounds(&state);
        let (view, view_end) = sections[4];
        let first_leaf = view + 8;
        let word = |buf: &[u8], i: usize| u32::from_le_bytes(buf[i..i + 4].try_into().unwrap());
        let eax = first_leaf + 12;
        let mut changed = state.clone();
        changed[eax] ^= 1;
        let expected = Error::SnapshotMachineMismatch(MachineMismatch::Cpuid {
            leaf: word(&state, first_leaf),
            subleaf: word(&state, first_leaf + 4),
            register: "EAX",
            saved: word(&changed, eax),
            host: word(&state, eax),
        });
        // The piece passes planning, but mmap would refuse the write-only descriptor.
        let dir = TempDir::new("restore-before-ram");
        let file = File::create(dir.path().join("ram")).unwrap();
        let page = rvisor_kernel_platform::dirty_page_bytes();
        file.set_len(page).unwrap();
        let pieces = [rvisor_vivid::ram_image::RamPiece {
            image_offset: 0,
            file: file.as_fd(),
            file_offset: 0,
            len: page,
        }];
        let assert_refused = |state: &[u8], expected| {
            let mut reader = Cursor::new(&ram);
            let streaming = X86_64Machine::restore(spinner_config(), state, &mut reader).err();
            let mapped = X86_64Machine::restore_mapped(spinner_config(), state, &pieces).err();
            let mut prepared = false;
            let partial = X86_64Machine::restore_partial(spinner_config(), state, &[], |_| {
                prepared = true;
                Ok(|_, _| Ok(()))
            })
            .err();
            assert_eq!([streaming, mapped, partial], [Some(expected); 3]);
            assert_eq!(reader.position(), 0);
            assert!(!prepared);
        };
        assert_refused(
            &changed,
            Error::SnapshotMalformed("machine view digest mismatch"),
        );
        let digest = sha2::Sha256::digest([&state[..8], &changed[view..view_end]].concat());
        changed[12..44].copy_from_slice(&digest);
        assert_refused(&changed, expected);

        let tsc_end = sections[2].1;
        let saved_khz = word(&state, tsc_end - 4);
        for rate in [0, u32::MAX] {
            let mut changed = state.clone();
            changed[tsc_end - 4..tsc_end].copy_from_slice(&rate.to_le_bytes());
            assert_refused(&changed, Error::Platform(PlatformError::InvalidArgument));
        }

        // The last vCPU's final (index, value) pair precedes the TSC frequency section.
        let last_msr = tsc_end - 8 - 12;
        let mut changed = state.clone();
        changed[last_msr] ^= 1;
        assert_refused(&changed, Error::Platform(PlatformError::InvalidArgument));

        let mut restored = X86_64Machine::restore(spinner_config(), &state, &mut Cursor::new(&ram))
            .unwrap()
            .start()
            .unwrap();
        restored.pause().unwrap();
        let isa = restored.save_isa_state().unwrap();
        let restored_khz = word(&isa, isa.len() - 4);
        eprintln!("guest TSC frequency: saved {saved_khz} kHz, restored {restored_khz} kHz");
        assert_ne!(saved_khz, 0);
        assert_eq!(restored_khz, saved_khz);
        assert_eq!(restored.stop(), MachineExit::Stopped);
    }

    pub(super) fn run_restore_into_a_differently_configured_machine_is_refused() {
        let Some(con_irq_line) = query_irq_line(0) else {
            return;
        };
        let Some(blk_irq_line) = query_irq_line(1) else {
            return;
        };
        let con_base = virtio_mmio_addr(0).expect("console mmio").raw();
        let blk_base = virtio_mmio_addr(1).expect("block mmio").raw();
        let guest =
            build_snapshot_round_trip_guest_elf(con_base, con_irq_line, blk_base, blk_irq_line, 16);

        let deadline = Instant::now() + FAULT_DEADLINE;
        let mut machine = X86_64Machine::start(
            MachineConfig {
                ram_bytes: MIN_RAM_BYTES,
                vcpus: 2,
                initrd: None,
                extra_cmdline: String::from("foo=bar"),
                console: ConsoleConfig {
                    output_capacity: 4096,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(make_block(&guest.disk, true, 64)),
                output_capacity: 8192,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut Cursor::new(guest.elf.clone()),
        )
        .expect("start guest for config-mismatch snapshot");

        while read_guest_u64(&machine, guest.pending_irq_armed_addr) == 0 {
            assert!(Instant::now() < deadline, "guest did not arm pending IRQ");
            thread::sleep(Duration::from_millis(1));
        }
        machine.pause().expect("pause guest");
        let state = machine.save_state().expect("save_state");
        let mut ram = Vec::new();
        machine.save_ram(&mut ram).expect("save_ram");
        assert_eq!(machine.stop(), MachineExit::Stopped);
        drop(machine);

        let base_cfg = || MachineConfig {
            ram_bytes: MIN_RAM_BYTES,
            vcpus: 2,
            initrd: None,
            extra_cmdline: String::from("foo=bar"),
            console: ConsoleConfig {
                output_capacity: 4096,
                input_capacity: 4096,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: Some(make_block(&guest.disk, true, 64)),
            output_capacity: 8192,
            agent_channel: None,
            extra: Default::default(),
        };

        let check_refused = |cfg: MachineConfig, blob: &[u8], expected_field: &'static str| {
            let mut reader = CountingReader::new(&ram);
            let err = match X86_64Machine::restore(cfg, blob, &mut reader) {
                Ok(_) => panic!("expected SnapshotConfigMismatch({expected_field}), got Ok"),
                Err(err) => err,
            };
            assert_eq!(
                err,
                Error::SnapshotConfigMismatch {
                    field: expected_field
                },
                "wrong error for differing {expected_field}"
            );
            assert_eq!(
                reader.bytes_read, 0,
                "restore read {0} bytes from RAM despite {expected_field} mismatch",
                reader.bytes_read
            );
        };

        // 1. RAM size differs.
        let mut cfg = base_cfg();
        cfg.ram_bytes = MIN_RAM_BYTES + 2 * 1024 * 1024;
        check_refused(cfg, &state, "ram_bytes");

        // 2. vCPU count differs.
        let mut cfg = base_cfg();
        cfg.vcpus = 1;
        check_refused(cfg, &state, "vcpus");

        // 3. Console output ring capacity differs.
        let mut cfg = base_cfg();
        cfg.console.output_capacity = 8192;
        check_refused(cfg, &state, "console.output_capacity");

        // 4. Console input ring capacity differs.
        let mut cfg = base_cfg();
        cfg.console.input_capacity = 8192;
        check_refused(cfg, &state, "console.input_capacity");

        // 4b. Console receive queue size differs.
        let mut cfg = base_cfg();
        cfg.console.input_queue_size = console::DEFAULT_INPUT_QUEUE_SIZE * 2;
        check_refused(cfg, &state, "console.input_queue_size");

        // 5. Root disk missing when snapshot had one.
        let mut cfg = base_cfg();
        cfg.root_disk = None;
        check_refused(cfg, &state, "root_disk");

        // 6. Root disk sector count differs.
        let bigger_disk = Arc::new(make_pattern_disk(32));
        let mut cfg = base_cfg();
        cfg.root_disk = Some(make_block(&bigger_disk, true, 64));
        check_refused(cfg, &state, "root_disk.sectors");

        // 7. Root disk read-only flag differs.
        let mut cfg = base_cfg();
        cfg.root_disk = Some(make_block(&guest.disk, false, 64));
        check_refused(cfg, &state, "root_disk.read_only");

        // 8. Root disk queue size differs.
        let mut cfg = base_cfg();
        cfg.root_disk = Some(make_block(&guest.disk, true, 32));
        check_refused(cfg, &state, "root_disk.queue_size");

        // 9. Platform config vCPU count tampered to disagree with machine config.
        let bounds = snapshot_section_bounds(&state);
        let (pc_start, pc_end) = bounds[1];
        assert_eq!(pc_end - pc_start, 12);
        let mut bad_pc_state = state.clone();
        bad_pc_state[pc_start + 8..pc_start + 12].copy_from_slice(&1u32.to_le_bytes());
        check_refused(base_cfg(), &bad_pc_state, "platform_config.vcpus");

        // 10. Root disk attached when snapshot had none.
        let spin_elf = build_two_vcpu_spinner_elf(0x20_5000, 0x1_0000);
        let mut no_disk_m = X86_64Machine::start(
            MachineConfig {
                ram_bytes: MIN_RAM_BYTES,
                vcpus: 2,
                initrd: None,
                extra_cmdline: String::new(),
                console: ConsoleConfig {
                    output_capacity: 4096,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: None,
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut Cursor::new(spin_elf),
        )
        .expect("start no-disk machine");
        no_disk_m.pause().expect("pause no-disk machine");
        let no_disk_state = no_disk_m.save_state().expect("save no-disk state");
        assert_eq!(no_disk_m.stop(), MachineExit::Stopped);
        drop(no_disk_m);
        check_refused(base_cfg(), &no_disk_state, "root_disk");

        // 11. Non-guest host configuration (`extra_cmdline` and `output_capacity`) may differ.
        let mut different_host_cfg = base_cfg();
        different_host_cfg.extra_cmdline = String::from("completely=different");
        different_host_cfg.output_capacity = 65536;
        let mut restored =
            X86_64Machine::restore(different_host_cfg, &state, &mut Cursor::new(&ram))
                .expect("restore with differing extra_cmdline and output_capacity must succeed")
                .start()
                .expect("start restored machine");
        assert_eq!(restored.stop(), MachineExit::Stopped);
    }

    pub(super) fn run_restore_refuses_a_machine_that_has_run_and_survives_corrupt_state() {
        // The RSS bound below is process-wide, so the body runs alone in a child of this binary.
        const HELPER_ENV: &str = "RVISOR_VIVID_CORRUPT_STATE_HELPER";
        const HELPER_DEADLINE: Duration = Duration::from_secs(120);
        if std::env::var_os(HELPER_ENV).is_none() {
            struct ChildGuard(Option<std::process::Child>);
            impl Drop for ChildGuard {
                fn drop(&mut self) {
                    if let Some(mut child) = self.0.take() {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                }
            }
            let exe = std::env::current_exe().expect("current_exe");
            let child = std::process::Command::new(exe)
                .env(HELPER_ENV, "1")
                .args([
                    "--exact",
                    "restore_refuses_a_machine_that_has_run_and_survives_corrupt_state",
                    "--test-threads=1",
                    "--nocapture",
                ])
                .stdout(std::process::Stdio::null())
                .spawn()
                .expect("spawn isolated helper");
            let mut guard = ChildGuard(Some(child));
            let deadline = Instant::now() + HELPER_DEADLINE;
            let status = loop {
                let child = guard.0.as_mut().expect("child");
                if let Some(status) = child.try_wait().expect("try_wait") {
                    guard.0 = None;
                    break status;
                }
                assert!(
                    Instant::now() < deadline,
                    "isolated corrupt-state helper timed out"
                );
                thread::sleep(Duration::from_millis(10));
            };
            assert!(status.success(), "isolated corrupt-state helper: {status}");
            return;
        }

        let Some(con_irq_line) = query_irq_line(0) else {
            return;
        };
        let Some(blk_irq_line) = query_irq_line(1) else {
            return;
        };

        // Part 1: restoring into a KVM machine whose vCPUs have already run is refused.
        {
            let kvm = Kvm::open().expect("open /dev/kvm");
            let used = X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig])
                .expect("build used machine");
            let registry = Arc::new(BackingRegistry::new());
            let host = LinuxHost::with_registry(Arc::clone(&registry));
            let reg = host.alloc_backing(2 * 1024 * 1024).expect("alloc backing");
            let ram = Arc::new(GuestRam::map(&registry, reg.id).expect("map ram"));
            let _ = host.release_region(reg.id);
            used.vm.set_ram(0, 0, &ram, false).expect("set_ram");
            ram.write(0x2000, &[0xe6, 0x80])
                .expect("write out 0x80, al");
            X86_64::set_boot_state(
                &used,
                &X86_64BootState {
                    rip: 0x2000,
                    rsi: 0,
                    long_mode: None,
                },
            )
            .expect("set_boot_state");
            let exit = used.vcpus[0].run().expect("run vcpu once");
            assert!(matches!(exit, VmExit::Pio { port: 0x80, .. }));
            assert!(used.vcpus[0].has_run());
            assert_eq!(used.vcpus[0].settle().expect("settle"), None);

            let mut isa = Vec::new();
            X86_64::save(&used, &mut isa).expect("save ISA state from settled used machine");
            assert_eq!(
                X86_64::restore(&used, &isa),
                Err(PlatformError::InvalidArgument),
                "restore into a machine whose vCPU has already run must be refused"
            );

            // Same ISA blob restores cleanly into a fresh unrun machine.
            let fresh = X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig])
                .expect("build fresh machine");
            X86_64::restore(&fresh, &isa).expect("restore into fresh unrun machine must succeed");
        }

        // Part 2: build a real active 2-vCPU snapshot with console + block + 8250 state.
        let con_base = virtio_mmio_addr(0).expect("console mmio").raw();
        let blk_base = virtio_mmio_addr(1).expect("block mmio").raw();
        let guest =
            build_snapshot_round_trip_guest_elf(con_base, con_irq_line, blk_base, blk_irq_line, 16);

        let deadline = Instant::now() + FAULT_DEADLINE;
        let mut machine = X86_64Machine::start(
            MachineConfig {
                ram_bytes: MIN_RAM_BYTES,
                vcpus: 2,
                initrd: None,
                extra_cmdline: String::new(),
                console: ConsoleConfig {
                    output_capacity: 4096,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(make_block(&guest.disk, true, 16)),
                output_capacity: 8192,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut Cursor::new(guest.elf),
        )
        .expect("start guest for corrupt-state tests");

        while read_guest_u64(&machine, guest.pending_irq_armed_addr) == 0 {
            assert!(Instant::now() < deadline, "guest did not arm pending IRQ");
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(machine.write_console_input(b"G"), 1);
        while read_guest_u64(&machine, guest.blk_reads_done_addr) < 2 {
            assert!(
                Instant::now() < deadline,
                "guest did not complete 2 block reads"
            );
            thread::sleep(Duration::from_millis(1));
        }
        machine.pause().expect("pause guest");
        let state = machine.save_state().expect("save_state");
        let mut ram = Vec::new();
        machine.save_ram(&mut ram).expect("save_ram");
        assert_eq!(machine.stop(), MachineExit::Stopped);
        drop(machine);

        let make_cfg = || MachineConfig {
            ram_bytes: MIN_RAM_BYTES,
            vcpus: 2,
            initrd: None,
            extra_cmdline: String::new(),
            console: ConsoleConfig {
                output_capacity: 4096,
                input_capacity: 4096,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: Some(make_block(&guest.disk, true, 16)),
            output_capacity: 8192,
            agent_channel: None,
            extra: Default::default(),
        };

        // 2a. Every truncation length 0..state.len() is refused without panic.
        for cut in 0..state.len() {
            let mut reader = CountingReader::new(&ram);
            let res = X86_64Machine::restore(make_cfg(), &state[..cut], &mut reader);
            assert!(
                matches!(res, Err(Error::SnapshotTruncated)),
                "truncation at {cut}/{} was not refused with SnapshotTruncated",
                state.len()
            );
            assert_eq!(reader.bytes_read, 0);
        }

        // 2b. Unknown versions, bad magic, trailing byte, and truncated RAM stream are refused.
        for ver in [0u32, 1, 2, 3, 5, 99, u32::MAX] {
            let mut bad_ver = state.clone();
            bad_ver[8..12].copy_from_slice(&ver.to_le_bytes());
            assert!(matches!(
                X86_64Machine::restore(make_cfg(), &bad_ver, &mut Cursor::new(&ram)),
                Err(Error::SnapshotUnsupportedVersion(v)) if v == ver
            ));
        }
        let mut bad_magic = state.clone();
        bad_magic[0] ^= 0xff;
        assert!(matches!(
            X86_64Machine::restore(make_cfg(), &bad_magic, &mut Cursor::new(&ram)),
            Err(Error::SnapshotBadMagic)
        ));
        let mut trailing = state.clone();
        trailing.push(0);
        assert!(matches!(
            X86_64Machine::restore(make_cfg(), &trailing, &mut Cursor::new(&ram)),
            Err(Error::SnapshotMalformed(_))
        ));
        assert!(matches!(
            X86_64Machine::restore(make_cfg(), &state, &mut Cursor::new(&ram[..ram.len() / 2])),
            Err(Error::Io(_))
        ));

        // Warm allocator caches with one clean restore/run/drop before sampling RSS.
        {
            let mut warm = X86_64Machine::restore(make_cfg(), &state, &mut Cursor::new(&ram))
                .expect("warm restore")
                .start()
                .expect("warm start");
            let _ = warm.wait_exit(Instant::now() + Duration::from_millis(5));
            let _ = warm.stop();
        }
        let rss_before = read_self_rss_bytes();

        // 2c. Every single-byte change across the entire device-state section, tried with 3 values.
        let bounds = snapshot_section_bounds(&state);
        let (dev_start, dev_end) = bounds[3];
        assert!(dev_end > dev_start);

        let mut refused_count = 0usize;
        let mut accepted_count = 0usize;
        for pos in dev_start..dev_end {
            let orig = state[pos];
            for mutated in [orig ^ 0x01, orig ^ 0x80, orig ^ 0xff] {
                let mut tampered = state.clone();
                tampered[pos] = mutated;
                match X86_64Machine::restore(make_cfg(), &tampered, &mut Cursor::new(&ram)) {
                    Err(_) => {
                        refused_count += 1;
                    }
                    Ok(prepared) => {
                        accepted_count += 1;
                        let mut m = prepared.start().expect("start accepted mutated machine");
                        let _ = m.wait_exit(Instant::now() + Duration::from_millis(6));
                        let _ = m.stop();
                        assert!(
                            m.console_output().snapshot().len() <= m.console_output().capacity(),
                            "console output exceeded cap for byte {pos} -> {mutated:#04x}"
                        );
                        assert!(
                            m.serial_output().snapshot().len() <= m.serial_output().capacity(),
                            "serial output exceeded cap for byte {pos} -> {mutated:#04x}"
                        );
                    }
                }
            }
        }
        assert!(
            refused_count > 0,
            "expected most single-byte mutations to be refused"
        );
        assert!(
            accepted_count > 0,
            "expected some benign single-byte mutations (e.g. 8250 SCR/DLL) to restore and run"
        );

        let rss_after = read_self_rss_bytes();
        let rss_growth = rss_after.saturating_sub(rss_before);
        assert!(
            rss_growth < 64 * 1024 * 1024,
            "monitor RSS grew by {} bytes across {} corrupt-state restores",
            rss_growth,
            (dev_end - dev_start) * 3
        );
    }

    pub(super) fn run_snapshot_and_restore_round_trip_across_twenty_cuts() {
        let Some(con_irq_line) = query_irq_line(0) else {
            return;
        };
        let Some(blk_irq_line) = query_irq_line(1) else {
            return;
        };
        let con_base = virtio_mmio_addr(0).expect("console mmio").raw();
        let blk_base = virtio_mmio_addr(1).expect("block mmio").raw();

        const NUM_SECTORS: usize = 32;
        const CUTS: usize = 20;
        const RECORD_LEN: usize = 16;

        let guest = build_snapshot_round_trip_guest_elf(
            con_base,
            con_irq_line,
            blk_base,
            blk_irq_line,
            NUM_SECTORS,
        );

        let make_cfg = || MachineConfig {
            ram_bytes: MIN_RAM_BYTES,
            vcpus: 2,
            initrd: None,
            extra_cmdline: String::new(),
            console: ConsoleConfig {
                output_capacity: 4096,
                input_capacity: 4096,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: Some(make_block(&guest.disk, true, 16)),
            output_capacity: 1024 * 1024,
            agent_channel: None,
            extra: Default::default(),
        };

        let mut all_console_bytes: Vec<u8> = Vec::new();
        let mut ram_buf: Vec<u8> = Vec::with_capacity(MIN_RAM_BYTES as usize);

        // Cut 0: deterministic pending interrupt at pause (vector 0x40 in LAPIC IRR, IF=0,
        // virtio-blk InterruptStatus cleared to 0 so only restored LAPIC IRR can deliver it).
        let (state0, bsp_at_cut0, ap_at_cut0) = {
            let deadline = Instant::now() + FAULT_DEADLINE;
            let mut m = X86_64Machine::start(make_cfg(), &mut Cursor::new(guest.elf))
                .expect("start initial 2-vCPU guest");

            while read_guest_u64(&m, guest.pending_irq_armed_addr) == 0
                || read_guest_u64(&m, guest.ap_counter_addr) == 0
                || read_guest_u64(&m, guest.bsp_counter_addr) == 0
            {
                assert!(Instant::now() < deadline, "guest did not arm pending IRQ");
                thread::sleep(Duration::from_millis(1));
            }

            m.pause().expect("pause at pending IRQ");
            assert_eq!(
                read_guest_u64(&m, guest.blk_irq_count_addr),
                0,
                "block IRQ must still be pending (undelivered) at pause"
            );
            let bsp = read_guest_u64(&m, guest.bsp_counter_addr);
            let ap = read_guest_u64(&m, guest.ap_counter_addr);
            let st = m.save_state().expect("save_state at cut 0");
            ram_buf.clear();
            m.save_ram(&mut ram_buf).expect("save_ram at cut 0");
            assert_eq!(m.stop(), MachineExit::Stopped);
            (st, bsp, ap)
        };

        let mut machine = X86_64Machine::restore(make_cfg(), &state0, &mut Cursor::new(&ram_buf))
            .expect("restore from pending-IRQ cut")
            .start()
            .expect("start restored machine after cut 0");

        let deadline = Instant::now() + FAULT_DEADLINE;
        assert!(
            read_guest_u64(&machine, guest.bsp_counter_addr) >= bsp_at_cut0,
            "BSP counter regressed after cut 0"
        );
        assert!(
            read_guest_u64(&machine, guest.ap_counter_addr) >= ap_at_cut0,
            "AP counter regressed after cut 0"
        );
        // Release the guest's RX poll so it executes `sti`; pending vector 0x40 must deliver.
        assert_eq!(machine.write_console_input(b"G"), 1);
        // The guest issues no new block request until its block ISR has run, so this count can
        // only leave zero through the interrupt that was pending at the save.
        while read_guest_u64(&machine, guest.blk_irq_count_addr) == 0 {
            assert!(
                Instant::now() < deadline,
                "the block interrupt pending in the local APIC at the save was not delivered \
                 after the restore (blk_reads={}, bsp={})",
                read_guest_u64(&machine, guest.blk_reads_done_addr),
                read_guest_u64(&machine, guest.bsp_counter_addr),
            );
            thread::sleep(Duration::from_millis(1));
        }
        while read_guest_u64(&machine, guest.blk_irq_count_addr) == 0
            || read_guest_u64(&machine, guest.con_irq_count_addr) == 0
            || read_guest_u64(&machine, guest.blk_reads_done_addr) < 2
            || machine.console_output().total_written() < (2 * RECORD_LEN) as u64
            || read_guest_u64(&machine, guest.bsp_counter_addr) <= bsp_at_cut0
            || read_guest_u64(&machine, guest.ap_counter_addr) <= ap_at_cut0
        {
            assert!(
                Instant::now() < deadline,
                "restored guest did not deliver pending IRQ and advance both vCPUs \
                 (blk_irq={}, con_irq={}, blk_reads={}, console_bytes={}, bsp={}, ap={})",
                read_guest_u64(&machine, guest.blk_irq_count_addr),
                read_guest_u64(&machine, guest.con_irq_count_addr),
                read_guest_u64(&machine, guest.blk_reads_done_addr),
                machine.console_output().total_written(),
                read_guest_u64(&machine, guest.bsp_counter_addr),
                read_guest_u64(&machine, guest.ap_counter_addr),
            );
            thread::sleep(Duration::from_millis(1));
        }

        // Now perform 20 live cuts at 20 different arbitrary moments while interrupts are enabled,
        // both vCPUs are counting, block reads are looping, and console TX is streaming.
        let delays_ms: [u64; CUTS] = [0, 1, 2, 0, 3, 1, 4, 0, 2, 5, 1, 0, 3, 2, 1, 0, 4, 2, 1, 3];
        let min_records_before_cut: [u64; CUTS] =
            [1, 2, 1, 3, 1, 4, 2, 1, 5, 2, 1, 3, 2, 4, 1, 2, 3, 1, 2, 3];

        let mut last_bsp = bsp_at_cut0;
        let mut last_ap = ap_at_cut0;
        let mut last_blk_reads = 0u64;

        for cut in 0..CUTS {
            let cut_deadline = Instant::now() + FAULT_DEADLINE;
            let target_bytes = min_records_before_cut[cut] * RECORD_LEN as u64;
            while machine.console_output().total_written() < target_bytes
                || read_guest_u64(&machine, guest.bsp_counter_addr) <= last_bsp
                || read_guest_u64(&machine, guest.ap_counter_addr) <= last_ap
                || read_guest_u64(&machine, guest.blk_reads_done_addr) <= last_blk_reads
            {
                assert!(
                    Instant::now() < cut_deadline,
                    "guest stalled before cut {cut} (bsp={}, ap={}, blk_reads={}, console_bytes={})",
                    read_guest_u64(&machine, guest.bsp_counter_addr),
                    read_guest_u64(&machine, guest.ap_counter_addr),
                    read_guest_u64(&machine, guest.blk_reads_done_addr),
                    machine.console_output().total_written(),
                );
                thread::sleep(Duration::from_millis(1));
            }
            if delays_ms[cut] > 0 {
                thread::sleep(Duration::from_millis(delays_ms[cut]));
            }

            machine.pause().expect("pause before cut");
            let chunk = machine.console_output().snapshot();
            assert_eq!(
                machine.console_output().total_written(),
                chunk.len() as u64,
                "console capture buffer overflowed before cut {cut}"
            );
            all_console_bytes.extend_from_slice(&chunk);

            let paused_bsp = read_guest_u64(&machine, guest.bsp_counter_addr);
            let paused_ap = read_guest_u64(&machine, guest.ap_counter_addr);
            let paused_blk = read_guest_u64(&machine, guest.blk_reads_done_addr);
            assert!(
                paused_bsp > last_bsp,
                "cut {cut}: BSP counter did not advance ({paused_bsp} <= {last_bsp})"
            );
            assert!(
                paused_ap > last_ap,
                "cut {cut}: AP counter did not advance ({paused_ap} <= {last_ap})"
            );
            assert!(
                paused_blk > last_blk_reads,
                "cut {cut}: block reads did not advance ({paused_blk} <= {last_blk_reads})"
            );

            let state = machine.save_state().expect("save_state at cut");
            ram_buf.clear();
            machine.save_ram(&mut ram_buf).expect("save_ram at cut");
            assert_eq!(machine.stop(), MachineExit::Stopped);
            drop(machine);

            machine = X86_64Machine::restore(make_cfg(), &state, &mut Cursor::new(&ram_buf))
                .expect("restore at cut")
                .start()
                .expect("start restored machine at cut");

            // Immediately after restore, counters must never restart from zero or go backwards.
            let immediate_bsp = read_guest_u64(&machine, guest.bsp_counter_addr);
            let immediate_ap = read_guest_u64(&machine, guest.ap_counter_addr);
            let immediate_blk = read_guest_u64(&machine, guest.blk_reads_done_addr);
            assert!(
                immediate_bsp >= paused_bsp,
                "cut {cut}: BSP counter regressed ({immediate_bsp} < {paused_bsp})"
            );
            assert!(
                immediate_ap >= paused_ap,
                "cut {cut}: AP counter regressed ({immediate_ap} < {paused_ap})"
            );
            assert!(
                immediate_blk >= paused_blk,
                "cut {cut}: block reads regressed ({immediate_blk} < {paused_blk})"
            );

            last_bsp = paused_bsp;
            last_ap = paused_ap;
            last_blk_reads = paused_blk;
        }

        // Let the final restored machine run past the 20th cut, then pause and collect final bytes.
        let final_deadline = Instant::now() + FAULT_DEADLINE;
        while machine.console_output().total_written() < (3 * RECORD_LEN) as u64
            || read_guest_u64(&machine, guest.bsp_counter_addr) <= last_bsp
            || read_guest_u64(&machine, guest.ap_counter_addr) <= last_ap
            || read_guest_u64(&machine, guest.blk_reads_done_addr) <= last_blk_reads
        {
            assert!(
                Instant::now() < final_deadline,
                "guest stalled after 20th cut"
            );
            thread::sleep(Duration::from_millis(1));
        }
        machine.pause().expect("final pause");
        let final_chunk = machine.console_output().snapshot();
        assert_eq!(
            machine.console_output().total_written(),
            final_chunk.len() as u64,
            "final console capture buffer overflowed"
        );
        all_console_bytes.extend_from_slice(&final_chunk);
        assert!(read_guest_u64(&machine, guest.blk_irq_count_addr) > 1);
        assert!(read_guest_u64(&machine, guest.con_irq_count_addr) > 1);
        assert_eq!(machine.stop(), MachineExit::Stopped);

        // Verify every single console byte across all 20 cuts: exact self-describing sequence
        // with zero lost or duplicated bytes and every disk sector checksum matching.
        assert!(
            all_console_bytes.len() >= (CUTS + 3) * RECORD_LEN,
            "too few console bytes captured: {}",
            all_console_bytes.len()
        );
        assert_eq!(
            all_console_bytes.len() % RECORD_LEN,
            0,
            "concatenated console output length {} is not a multiple of {RECORD_LEN}",
            all_console_bytes.len()
        );
        let record_count = all_console_bytes.len() / RECORD_LEN;
        for seq in 0..record_count {
            let sec = seq % NUM_SECTORS;
            let chk = (guest.sector_sums[sec] & 0xffff) as u16;
            let expected = format!("{seq:08x}:{sec:02x}{chk:04x}\n");
            let actual = &all_console_bytes[seq * RECORD_LEN..(seq + 1) * RECORD_LEN];
            assert_eq!(
                actual,
                expected.as_bytes(),
                "console record {seq} mismatch across snapshot/restore cuts \
                 (got {:?}, expected {:?})",
                String::from_utf8_lossy(actual),
                expected
            );
        }
    }

    struct UnackedBlkIrqGuest {
        elf: Vec<u8>,
        disk: Arc<Vec<u8>>,
        irq_count_addr: u64,
        armed_addr: u64,
        first_irq_status_addr: u64,
        armed_irq_status_addr: u64,
        lapic_irr_at_arm_addr: u64,
        lapic_isr_at_arm_addr: u64,
        second_irq_status_before_addr: u64,
        second_irq_status_after_addr: u64,
        second_acked_addr: u64,
    }

    fn build_unacked_blk_irq_guest_elf(blk_base: u64, blk_irq_line: u32) -> UnackedBlkIrqGuest {
        const Q_SIZE: u16 = 16;
        const IRQ_VECTOR: u8 = 0x40;

        const SEG_BASE: u64 = 0x20_0000;
        const SEG_LEN: usize = 0x0c000;
        const CODE_OFF: usize = 0x0000;
        const ISR_OFF: usize = 0x1000;
        const PML4_OFF: usize = 0x2000;
        const PDPT_OFF: usize = 0x3000;
        const PD0_OFF: usize = 0x4000;
        const PD3_OFF: usize = 0x5000;
        const IDT_OFF: usize = 0x6000;
        const DATA_OFF: usize = 0x7000;
        const VQ_DESC_OFF: usize = 0x8000;
        const VQ_AVAIL_OFF: usize = 0x9000;
        const VQ_USED_OFF: usize = 0xa000;
        const BLK_BUF_OFF: usize = 0xb000;

        const CODE_ADDR: u64 = SEG_BASE + CODE_OFF as u64;
        const ISR_ADDR: u64 = SEG_BASE + ISR_OFF as u64;
        const PML4_ADDR: u64 = SEG_BASE + PML4_OFF as u64;
        const IDT_ADDR: u64 = SEG_BASE + IDT_OFF as u64;
        const IDTR_ADDR: u64 = SEG_BASE + DATA_OFF as u64;
        const IRQ_COUNT_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x10;
        const ARMED_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x18;
        const FIRST_IRQ_STATUS_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x20;
        const ARMED_IRQ_STATUS_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x28;
        const LAPIC_IRR_AT_ARM_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x30;
        const LAPIC_ISR_AT_ARM_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x38;
        const SECOND_IRQ_STATUS_BEFORE_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x40;
        const SECOND_IRQ_STATUS_AFTER_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x48;
        const SECOND_ACKED_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x50;
        const VQ_DESC_ADDR: u64 = SEG_BASE + VQ_DESC_OFF as u64;
        const VQ_AVAIL_ADDR: u64 = SEG_BASE + VQ_AVAIL_OFF as u64;
        const VQ_USED_ADDR: u64 = SEG_BASE + VQ_USED_OFF as u64;
        const BLK_REQ_ADDR: u64 = SEG_BASE + BLK_BUF_OFF as u64;
        const BLK_STATUS_ADDR: u64 = SEG_BASE + BLK_BUF_OFF as u64 + 0x100;
        const BLK_DATA_ADDR: u64 = SEG_BASE + BLK_BUF_OFF as u64 + 0x200;

        let lapic_base = u64::from(LAPIC_ADDR);
        let ioapic_base = u64::from(IOAPIC_ADDR);
        let disk = make_pattern_disk(1);

        let mut seg = vec![0u8; SEG_LEN];
        init_identity_page_tables(&mut seg, PML4_OFF, PDPT_OFF, PD0_OFF, PD3_OFF, SEG_BASE);
        install_idt_gate(&mut seg, IDT_OFF, DATA_OFF, IDT_ADDR, IRQ_VECTOR, ISR_ADDR);

        // Pre-fill words checked for zero with a sentinel so unwritten slots fail loudly.
        for off in [0x30usize, 0x38, 0x48] {
            seg[DATA_OFF + off..DATA_OFF + off + 8].copy_from_slice(&u64::MAX.to_le_bytes());
        }

        write_vq_desc(
            &mut seg,
            VQ_DESC_OFF,
            0,
            BLK_REQ_ADDR,
            16,
            VIRTQ_DESC_F_NEXT,
            1,
        );
        write_vq_desc(
            &mut seg,
            VQ_DESC_OFF,
            1,
            BLK_DATA_ADDR,
            512,
            VIRTQ_DESC_F_WRITE | VIRTQ_DESC_F_NEXT,
            2,
        );
        write_vq_desc(
            &mut seg,
            VQ_DESC_OFF,
            2,
            BLK_STATUS_ADDR,
            1,
            VIRTQ_DESC_F_WRITE,
            0,
        );
        seg[VQ_AVAIL_OFF + 2..VQ_AVAIL_OFF + 4].copy_from_slice(&1u16.to_le_bytes());
        seg[VQ_AVAIL_OFF + 4..VQ_AVAIL_OFF + 6].copy_from_slice(&0u16.to_le_bytes());
        seg[BLK_BUF_OFF..BLK_BUF_OFF + 16].copy_from_slice(&encode_blk_hdr(VIRTIO_BLK_T_IN, 0));
        seg[BLK_BUF_OFF + 0x100] = 0xff;

        // First interrupt intentionally skips InterruptACK so InterruptStatus stays set after EOI.
        let mut isr = Asm64::new();
        isr.push(&[0x50, 0x51, 0x52]); // push rax; push rcx; push rdx
        isr.mov_rcx_imm64(blk_base);
        isr.mov_eax_m32_rcx_disp(REG_INTERRUPT_STATUS as u32);
        isr.mov_rdx_imm64(IRQ_COUNT_ADDR);
        isr.cmp_m64_rdx_imm8(0);
        let jne_later_irq = isr.jne_placeholder();

        isr.mov_rdx_imm64(FIRST_IRQ_STATUS_ADDR);
        isr.push(&[0x48, 0x89, 0x02]); // mov [rdx], rax
        isr.mov_rdx_imm64(IRQ_COUNT_ADDR);
        isr.inc_m64_rdx();
        let jmp_eoi = isr.jmp_placeholder();

        let later_irq_pos = isr.pos();
        isr.patch(jne_later_irq, later_irq_pos);
        isr.mov_rdx_imm64(SECOND_IRQ_STATUS_BEFORE_ADDR);
        isr.push(&[0x48, 0x89, 0x02]); // mov [rdx], rax
        isr.mov_m32_rcx_disp_eax(REG_INTERRUPT_ACK as u32);
        isr.mov_eax_m32_rcx_disp(REG_INTERRUPT_STATUS as u32);
        isr.mov_rdx_imm64(SECOND_IRQ_STATUS_AFTER_ADDR);
        isr.push(&[0x48, 0x89, 0x02]); // mov [rdx], rax
        isr.mov_rdx_imm64(SECOND_ACKED_ADDR);
        isr.inc_m64_rdx();
        isr.mov_rdx_imm64(IRQ_COUNT_ADDR);
        isr.inc_m64_rdx();

        let eoi_pos = isr.pos();
        isr.patch(jmp_eoi, eoi_pos);
        isr.mov_rax_imm64(lapic_base);
        isr.mov_m32_rax_disp_imm32(0xb0, 0);
        isr.push(&[0x5a, 0x59, 0x58, 0x48, 0xcf]); // pop rdx; pop rcx; pop rax; iretq
        assert!(isr.0.len() <= 0x1000);
        seg[ISR_OFF..ISR_OFF + isr.0.len()].copy_from_slice(&isr.0);

        let mut code = Asm64::new();
        code.emit_apic_and_ioapic_setup(
            PML4_ADDR,
            IDTR_ADDR,
            lapic_base,
            ioapic_base,
            blk_irq_line,
            IRQ_VECTOR,
        );
        code.emit_virtio_blk_bringup(
            blk_base,
            u32::from(Q_SIZE),
            VQ_DESC_ADDR,
            VQ_AVAIL_ADDR,
            VQ_USED_ADDR,
        );
        code.mov_m32_rax_disp_imm32(REG_QUEUE_NOTIFY as u32, 0);

        code.mov_rdx_imm64(IRQ_COUNT_ADDR);
        let wait_first_irq = code.pos();
        code.push(&[0xfa]); // cli
        code.cmp_m64_rdx_imm8(0);
        let jne_after_first = code.jne_placeholder();
        code.push(&[0xfb, 0xf4]); // sti; hlt
        code.jmp_back(wait_first_irq);
        let after_first = code.pos();
        code.patch(jne_after_first, after_first);

        // Snapshot InterruptStatus and LAPIC IRR/ISR while IF=0 right before signaling armed.
        code.mov_rcx_imm64(blk_base);
        code.mov_eax_m32_rcx_disp(REG_INTERRUPT_STATUS as u32);
        code.mov_rdx_imm64(ARMED_IRQ_STATUS_ADDR);
        code.push(&[0x48, 0x89, 0x02]); // mov [rdx], rax

        code.mov_rcx_imm64(lapic_base);
        code.push(&[0x31, 0xc0]); // xor eax, eax
        for i in 0u32..8 {
            code.push(&[0x0b, 0x81]); // or eax, dword ptr [rcx + disp32]
            code.push(&(0x200 + i * 0x10).to_le_bytes());
        }
        code.mov_rdx_imm64(LAPIC_IRR_AT_ARM_ADDR);
        code.push(&[0x48, 0x89, 0x02]); // mov [rdx], rax

        code.push(&[0x31, 0xc0]); // xor eax, eax
        for i in 0u32..8 {
            code.push(&[0x0b, 0x81]); // or eax, dword ptr [rcx + disp32]
            code.push(&(0x100 + i * 0x10).to_le_bytes());
        }
        code.mov_rdx_imm64(LAPIC_ISR_AT_ARM_ADDR);
        code.push(&[0x48, 0x89, 0x02]); // mov [rdx], rax

        code.mov_rdx_imm64(ARMED_ADDR);
        code.mov_m64_rdx_imm32(1);

        code.mov_rdx_imm64(IRQ_COUNT_ADDR);
        let idle_loop = code.pos();
        code.push(&[0xfa]); // cli
        code.cmp_m64_rdx_imm8(2);
        let jae_done = code.jae_placeholder();
        code.push(&[0xfb, 0xf4]); // sti; hlt
        code.jmp_back(idle_loop);
        let done_pos = code.pos();
        code.patch(jae_done, done_pos);
        let done_halt = code.pos();
        code.push(&[0xfb, 0xf4]); // sti; hlt
        code.jmp_back(done_halt);

        assert!(code.0.len() <= 0x1000, "code size {}", code.0.len());
        seg[CODE_OFF..CODE_OFF + code.0.len()].copy_from_slice(&code.0);

        let elf = build_elf64(
            CODE_ADDR,
            &[ElfPhdrSpec {
                p_offset: 0x200,
                p_paddr: SEG_BASE,
                p_filesz: seg.len() as u64,
                p_memsz: seg.len() as u64,
            }],
            &[(0x200, &seg)],
        );

        UnackedBlkIrqGuest {
            elf,
            disk: Arc::new(disk),
            irq_count_addr: IRQ_COUNT_ADDR,
            armed_addr: ARMED_ADDR,
            first_irq_status_addr: FIRST_IRQ_STATUS_ADDR,
            armed_irq_status_addr: ARMED_IRQ_STATUS_ADDR,
            lapic_irr_at_arm_addr: LAPIC_IRR_AT_ARM_ADDR,
            lapic_isr_at_arm_addr: LAPIC_ISR_AT_ARM_ADDR,
            second_irq_status_before_addr: SECOND_IRQ_STATUS_BEFORE_ADDR,
            second_irq_status_after_addr: SECOND_IRQ_STATUS_AFTER_ADDR,
            second_acked_addr: SECOND_ACKED_ADDR,
        }
    }

    pub(super) fn run_restore_raises_a_device_interrupt_the_saved_state_still_holds() {
        let Some(blk_irq_line) = query_blk_irq_line() else {
            return;
        };
        let blk_base = virtio_mmio_addr(1).expect("block mmio").raw();
        let guest = build_unacked_blk_irq_guest_elf(blk_base, blk_irq_line);

        let make_cfg = || MachineConfig {
            ram_bytes: MIN_RAM_BYTES,
            vcpus: 1,
            initrd: None,
            extra_cmdline: String::new(),
            console: ConsoleConfig {
                output_capacity: 4096,
                input_capacity: 4096,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: Some(make_block(&guest.disk, true, 16)),
            output_capacity: 4096,
            agent_channel: None,
            extra: Default::default(),
        };

        let mut machine = X86_64Machine::start(make_cfg(), &mut Cursor::new(guest.elf))
            .expect("start unacked-IRQ guest");

        let arm_deadline = Instant::now() + FAULT_DEADLINE;
        loop {
            let armed = read_guest_u64(&machine, guest.armed_addr);
            let irq_count = read_guest_u64(&machine, guest.irq_count_addr);
            assert!(
                irq_count <= 1,
                "unexpected extra interrupt before pause (irq_count={irq_count})"
            );
            if armed == 1 && irq_count == 1 {
                break;
            }
            assert!(
                Instant::now() < arm_deadline,
                "guest did not arm with unacked InterruptStatus (armed={armed}, irq_count={irq_count})"
            );
            thread::sleep(Duration::from_millis(1));
        }

        machine.pause().expect("pause armed guest");
        assert_eq!(read_guest_u64(&machine, guest.irq_count_addr), 1);
        assert_eq!(
            read_guest_u64(&machine, guest.first_irq_status_addr),
            u64::from(INTERRUPT_VRING)
        );
        assert_eq!(
            read_guest_u64(&machine, guest.armed_irq_status_addr),
            u64::from(INTERRUPT_VRING)
        );
        assert_eq!(read_guest_u64(&machine, guest.lapic_irr_at_arm_addr), 0);
        assert_eq!(read_guest_u64(&machine, guest.lapic_isr_at_arm_addr), 0);
        assert_eq!(read_guest_u64(&machine, guest.second_acked_addr), 0);

        let state = machine.save_state().expect("save_state");
        let mut ram = Vec::new();
        machine.save_ram(&mut ram).expect("save_ram");

        // Control: shows the guest is not being woken by anything else when resumed without restore.
        machine.resume();
        thread::sleep(Duration::from_millis(200));
        machine
            .pause()
            .expect("pause original machine after control");
        assert_eq!(
            read_guest_u64(&machine, guest.irq_count_addr),
            1,
            "control failed: original guest received another interrupt without restore"
        );
        assert_eq!(read_guest_u64(&machine, guest.second_acked_addr), 0);
        assert_eq!(machine.stop(), MachineExit::Stopped);
        drop(machine);

        let mut restored = X86_64Machine::restore(make_cfg(), &state, &mut Cursor::new(&ram))
            .expect("restore machine with unacked InterruptStatus")
            .start()
            .expect("start restored machine");

        let restore_deadline = Instant::now() + FAULT_DEADLINE;
        while read_guest_u64(&restored, guest.irq_count_addr) < 2
            || read_guest_u64(&restored, guest.second_acked_addr) == 0
        {
            assert!(
                Instant::now() < restore_deadline,
                "restored guest did not receive re-raised device interrupt \
                 (irq_count={}, second_acked={}, status_before={}, status_after={})",
                read_guest_u64(&restored, guest.irq_count_addr),
                read_guest_u64(&restored, guest.second_acked_addr),
                read_guest_u64(&restored, guest.second_irq_status_before_addr),
                read_guest_u64(&restored, guest.second_irq_status_after_addr),
            );
            thread::sleep(Duration::from_millis(1));
        }

        restored.pause().expect("pause restored machine");
        assert_eq!(read_guest_u64(&restored, guest.irq_count_addr), 2);
        assert_eq!(read_guest_u64(&restored, guest.second_acked_addr), 1);
        assert_eq!(
            read_guest_u64(&restored, guest.second_irq_status_before_addr),
            u64::from(INTERRUPT_VRING)
        );
        assert_eq!(
            read_guest_u64(&restored, guest.second_irq_status_after_addr),
            0
        );
        assert_eq!(restored.stop(), MachineExit::Stopped);
    }
}

/// The pinned guest kernel boots from an uncompressed image to user space on the virtio console,
/// with the root filesystem on the virtio block device.
#[test]
fn linux_boots_to_user_space_with_its_root_on_virtio_block() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid boot test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_linux_boots_to_user_space();
}

#[test]
fn linux_guest_runs_init_from_an_initial_ram_disk() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid boot test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::boot_initial_ram_disk(false, true);
}

/// The RAM disk's `/init` runs first with a root disk attached too.
#[test]
fn linux_guest_runs_init_from_an_initial_ram_disk_before_its_root_disk() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid boot test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::boot_initial_ram_disk(true, true);
}

#[test]
fn linux_guest_boots_root_disk_when_initial_ram_disk_has_no_init() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid boot test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::boot_initial_ram_disk(true, false);
}

/// With more than one vCPU configured, the guest reports every processor online.
#[test]
fn every_configured_vcpu_comes_online_in_the_guest() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid SMP test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_every_configured_vcpu_comes_online();
}

/// A command sent over the agent channel runs in the guest; its output and exit status come back.
#[test]
fn exec_through_the_agent_channel_returns_output_and_exit_status() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid guest-agent exec test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_exec_through_the_agent_channel();
}

/// A guest reset ends the machine loop with a result that says so. So does a guest power-off, with a
/// different result, on a machine that has a way for the guest to ask for one.
#[test]
fn guest_reset_and_power_off_are_reported_distinctly() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid reset/power-off test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_guest_reset_and_power_off_are_reported_distinctly();
}

/// A guest that faults beyond recovery (a triple fault on x86-64) ends the machine loop with an
/// error. So does a kernel image whose segments fall outside guest RAM, overlap each other or the
/// boot data, or overflow an address: it is refused before any vCPU runs. Neither panics or hangs.
#[test]
fn fatal_guest_exit_and_malformed_kernel_image_end_with_an_error() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid fatal-exit test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_fatal_exit_and_malformed_images();
}

/// After pause returns, the guest makes no progress and no device writes guest RAM: a counter the
/// guest increments and the contents of an in-flight request's buffers stay unchanged for as long
/// as the machine is paused, and the machine can be saved. Resume continues the guest with nothing
/// lost: every request that was in flight completes exactly once.
#[test]
fn pause_stops_every_vcpu_and_device_and_resume_continues() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid pause/resume test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_pause_stops_every_vcpu_and_device_and_resume_continues();
}

/// Host bytes written to the virtio console reach a halted guest across two interrupts without
/// adding `QueueNotify` vCPU exits, and `InterruptACK` clears `InterruptStatus` to zero.
#[test]
fn console_input_reaches_guest_and_interrupt_ack_clears_status() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid console-input test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_console_input_reaches_guest_and_interrupt_ack_clears_status();
}

/// Host console input written while the machine is paused stays in the bounded host-side ring
/// without touching guest RAM until `resume`, then arrives with no further host call.
#[test]
fn console_input_waits_while_paused_and_delivers_on_resume() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid paused console-input test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_console_input_waits_while_paused_and_delivers_on_resume();
}

/// The Linux guest's root is mounted read-write and a file created there is written, synced and
/// read back, on both the plain fixture image and the image with the ext4 quota and project features.
#[test]
fn linux_root_is_writable_on_plain_and_quota_images() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid writable-root test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_linux_root_is_writable_on_plain_and_quota_images();
}

/// The guest kernel has ext4's security and ACL attributes: a file capability on the root disk
/// takes effect for an unprivileged user, and an ACL lets in a user the mode keeps out.
#[test]
fn linux_guest_honours_file_capabilities_and_acls_on_ext4() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid ext4 attribute test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_linux_guest_honours_file_capabilities_and_acls_on_ext4();
}

/// The Linux guest mounts an overlay whose writes land in the upper and leave the lower alone,
/// and has EROFS among its filesystems.
#[test]
fn linux_guest_has_overlayfs_and_erofs() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid overlayfs test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_linux_guest_has_overlayfs_and_erofs();
}

/// A Linux guest sees each extra disk under the next `vd` name with its own size and read-only
/// flag, reads what the host put there and writes what the host then finds; a machine with more
/// devices than interrupt lines does not start.
#[test]
fn linux_guest_reads_and_writes_extra_disks_by_name() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid extra-disk test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_linux_guest_reads_and_writes_extra_disks_by_name();
}

/// A Linux guest mounts an overlay whose lower is a read-only extra disk and whose upper is a
/// writable one; a write through it reaches the upper disk and the lower disk is unchanged.
#[test]
fn linux_overlay_of_a_lower_disk_and_an_upper_disk() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid two-disk overlay test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_linux_overlay_of_a_lower_disk_and_an_upper_disk();
}

/// A Linux guest gets a mapped file as `/dev/pmem0`, mounts the filesystem on it with `dax`, runs a
/// program from it and writes to it; the host's file is not written.
#[test]
fn linux_guest_maps_a_file_as_persistent_memory() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid mapped-file test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_linux_guest_maps_a_file_as_persistent_memory();
}

/// Mapped memory that starts empty is supplied by its resolver where the guest first touches
/// it, by a copy or by mapping a file, and only there.
#[test]
fn linux_guest_uses_lazily_supplied_mapped_memory() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid lazy mapped memory test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_linux_guest_uses_lazily_supplied_mapped_memory();
}

/// Mapped memory can be supplied ahead of the guest from any thread, before the machine starts
/// and while it runs: the resolver is not called for what is there, and supplying again leaves
/// what the guest wrote.
#[test]
fn mapped_memory_is_supplied_ahead_of_the_guest() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid supply-ahead test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_mapped_memory_is_supplied_ahead_of_the_guest();
}

/// A lazy mapped device with ranges for its resolver: the rest holds what was placed while the
/// machine was built and reads as zeroes elsewhere, a save hands over what the guest wrote
/// there and no page of zeroes, and a restore from the parts and the saved pages reads the same.
#[test]
fn lazy_mapped_device_watches_only_its_missing_ranges() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid mapped ranges test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_lazy_mapped_device_watches_only_its_missing_ranges();
}

/// A resolver that fails leaves its page inaccessible: the vCPU that touches it ends the machine
/// with a platform error, and stopping the machine does not hang.
#[test]
fn lazy_mapped_resolver_failure_ends_the_machine() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid lazy mapped memory failure test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_lazy_mapped_resolver_failure_ends_the_machine();
}

/// A mapped file whose length the guest cannot map is refused by a start and by a restore, and
/// a save keeps nothing of mapped memory that was only read.
#[test]
fn mapped_file_length_is_checked_and_memory_only_read_is_not_saved() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid mapped-file checks test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_mapped_file_length_is_checked_and_memory_only_read_is_not_saved();
}

/// A save hands over the mapped memory the guest wrote. A machine restored with resolvers that
/// supply the files with those pages over them keeps its mount and its open file, and its own
/// save keeps what it holds alone.
#[test]
fn snapshot_and_restore_keep_mapped_memory() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid mapped-memory snapshot test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_snapshot_and_restore_keep_mapped_memory();
}

/// A machine saved with extra disks restores only into one with the same list, and the restored
/// guest keeps its open file on one and reads and writes both.
#[test]
fn snapshot_and_restore_keep_extra_disks() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid extra-disk snapshot test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_snapshot_and_restore_keep_extra_disks();
}

/// Typing commands into `hvc0` on the Linux fixture executes them in the guest shell and reboots
/// cleanly to `MachineExit::Reset`.
#[test]
fn linux_console_input_runs_shell_commands_and_reboots() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid Linux console-input test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_linux_console_input_runs_shell_commands_and_reboots();
}

/// A process in the guest holding a value in memory and a file open at an offset continues after
/// the machine is saved, destroyed, rebuilt from the stored configuration and restored.
#[test]
fn snapshot_and_restore_keep_guest_memory_and_an_open_file_offset() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid Linux snapshot test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_snapshot_and_restore_keep_guest_memory_and_an_open_file_offset();
}

/// Restoring saved state into a machine built from a different configuration is refused before
/// any guest state is set.
#[test]
fn restore_into_a_differently_configured_machine_is_refused() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid restore config test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_restore_into_a_differently_configured_machine_is_refused();
}

/// Restore into a machine whose vCPUs have already run is refused. Saved state that is truncated
/// at any point, carries an unknown version, or has had any single byte of its device state changed
/// is either refused or restores a machine that still upholds every bound in this file; it never
/// panics.
#[test]
fn restore_refuses_a_machine_that_has_run_and_survives_corrupt_state() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid corrupt-state restore test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_restore_refuses_a_machine_that_has_run_and_survives_corrupt_state();
}

/// A two-vCPU hand-assembled guest with interrupts enabled, memory counters, block reads, and
/// self-describing console output continues cleanly across a deterministic pending-interrupt cut
/// and 20 arbitrary live save/restore cuts with no counter regression, disk mismatch, or lost or
/// duplicated console byte.
#[test]
fn snapshot_and_restore_round_trip_across_twenty_cuts() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid snapshot round-trip test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_snapshot_and_restore_round_trip_across_twenty_cuts();
}

/// Restoring a snapshot whose virtio device still holds a non-zero `InterruptStatus` with nothing
/// pending in the interrupt controller re-raises the device interrupt and wakes a halted guest.
#[test]
fn restore_raises_a_device_interrupt_the_saved_state_still_holds() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid unacked-IRQ restore test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    x86_64_machine_tests::run_restore_raises_a_device_interrupt_the_saved_state_still_holds();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod mapped_restore_tests {
    use core::sync::atomic::{AtomicU64, Ordering};
    use std::fs::{self, File, OpenOptions};
    use std::io::{Cursor, Seek, SeekFrom, Write};
    use std::os::fd::AsFd;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use rvisor_kernel_core::PlatformError;
    use rvisor_kernel_platform::{Kvm, dirty_page_bytes};
    use rvisor_vivid::console;
    use rvisor_vivid::error::Error;
    use rvisor_vivid::loader::EM_X86_64;
    use rvisor_vivid::mem::GuestAddress;
    use rvisor_vivid::ram_image::RamPiece;
    use rvisor_vivid::x86_64::layout::{
        HIGH_RAM_START, MIN_RAM_BYTES, MMIO_WINDOW_START, RAM_ALIGN, virtio_mmio_addr,
    };
    use rvisor_vivid::x86_64::{ConsoleConfig, MachineConfig, MachineExit, X86_64Machine};

    const DEADLINE: Duration = Duration::from_secs(10);
    const SEG_BASE: u64 = 0x10_0000;
    const TARGET_ADDR: u64 = 0x20_0000;
    const SENTINEL_ADDR: u64 = 0x20_1000;
    const TRIGGER_OFF: usize = 0x0f00;

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct MappedTempDir(PathBuf);

    impl MappedTempDir {
        fn new(tag: &str) -> Self {
            let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rvisor-vivid-mapped-{tag}-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for MappedTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct StopOnDrop(X86_64Machine);

    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            let _ = self.0.stop();
        }
    }

    fn require_kvm() -> bool {
        match Kvm::open() {
            Ok(_) => true,
            Err(PlatformError::Unsupported) => {
                eprintln!("skipping Vivid mapped-restore test: /dev/kvm is not available");
                false
            }
            Err(err) => panic!("unexpected Kvm::open() error: {err:?}"),
        }
    }

    fn make_cfg(ram_bytes: u64) -> MachineConfig {
        MachineConfig {
            ram_bytes,
            vcpus: 1,
            initrd: None,
            extra_cmdline: String::new(),
            console: ConsoleConfig {
                output_capacity: 4096,
                input_capacity: 4096,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: None,
            output_capacity: 4096,
            agent_channel: None,
            extra: Default::default(),
        }
    }

    fn build_single_seg_elf(paddr: u64, entry: u64, seg: &[u8]) -> Vec<u8> {
        const EHDR: usize = 64;
        const PHDR: usize = 56;
        const PAYLOAD_OFF: usize = 0x1000;
        let mut img = vec![0u8; PAYLOAD_OFF + seg.len()];
        img[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        img[4] = 2; // ELFCLASS64
        img[5] = 1; // ELFDATA2LSB
        img[6] = 1; // EV_CURRENT
        img[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        img[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
        img[20..24].copy_from_slice(&1u32.to_le_bytes());
        img[24..32].copy_from_slice(&entry.to_le_bytes());
        img[32..40].copy_from_slice(&(EHDR as u64).to_le_bytes());
        img[52..54].copy_from_slice(&(EHDR as u16).to_le_bytes());
        img[54..56].copy_from_slice(&(PHDR as u16).to_le_bytes());
        img[56..58].copy_from_slice(&1u16.to_le_bytes());

        img[EHDR..EHDR + 4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
        img[EHDR + 8..EHDR + 16].copy_from_slice(&(PAYLOAD_OFF as u64).to_le_bytes());
        img[EHDR + 16..EHDR + 24].copy_from_slice(&paddr.to_le_bytes());
        img[EHDR + 24..EHDR + 32].copy_from_slice(&paddr.to_le_bytes());
        img[EHDR + 32..EHDR + 40].copy_from_slice(&(seg.len() as u64).to_le_bytes());
        img[EHDR + 40..EHDR + 48].copy_from_slice(&(seg.len() as u64).to_le_bytes());
        img[PAYLOAD_OFF..PAYLOAD_OFF + seg.len()].copy_from_slice(seg);
        img
    }

    // Builds 5 pages of 2 MiB identity page tables at `pml4_off` mapping [0, 1 GiB),
    // [3 GiB, 4 GiB) (RAM below MMIO_WINDOW_START + MMIO above it), and [4 GiB, 5 GiB).
    fn write_extended_page_tables(seg: &mut [u8], pml4_off: usize) {
        const PAGE_PRESENT_RW: u64 = 0x3;
        const PAGE_2M_RAM: u64 = 0x83;
        const PAGE_2M_MMIO: u64 = 0x93;

        let pdpt_off = pml4_off + 0x1000;
        let pd0_off = pml4_off + 0x2000;
        let pd3_off = pml4_off + 0x3000;
        let pd4_off = pml4_off + 0x4000;

        let pdpt_addr = SEG_BASE + pdpt_off as u64;
        let pd0_addr = SEG_BASE + pd0_off as u64;
        let pd3_addr = SEG_BASE + pd3_off as u64;
        let pd4_addr = SEG_BASE + pd4_off as u64;

        seg[pml4_off..pml4_off + 8].copy_from_slice(&(pdpt_addr | PAGE_PRESENT_RW).to_le_bytes());
        seg[pdpt_off..pdpt_off + 8].copy_from_slice(&(pd0_addr | PAGE_PRESENT_RW).to_le_bytes());
        seg[pdpt_off + 3 * 8..pdpt_off + 4 * 8]
            .copy_from_slice(&(pd3_addr | PAGE_PRESENT_RW).to_le_bytes());
        seg[pdpt_off + 4 * 8..pdpt_off + 5 * 8]
            .copy_from_slice(&(pd4_addr | PAGE_PRESENT_RW).to_le_bytes());

        for i in 0u64..512 {
            let idx = (i as usize) * 8;
            let e0 = (i * (2 * 1024 * 1024)) | PAGE_2M_RAM;
            seg[pd0_off + idx..pd0_off + idx + 8].copy_from_slice(&e0.to_le_bytes());

            let pa3 = 0xc000_0000u64 + i * (2 * 1024 * 1024);
            let flags3 = if pa3 < MMIO_WINDOW_START {
                PAGE_2M_RAM
            } else {
                PAGE_2M_MMIO
            };
            seg[pd3_off + idx..pd3_off + idx + 8].copy_from_slice(&(pa3 | flags3).to_le_bytes());

            let e4 = (0x1_0000_0000u64 + i * (2 * 1024 * 1024)) | PAGE_2M_RAM;
            seg[pd4_off + idx..pd4_off + idx + 8].copy_from_slice(&e4.to_le_bytes());
        }
    }

    fn emit_mov_r64_imm64(code: &mut Vec<u8>, reg_op: u8, val: u64) {
        code.extend_from_slice(&[0x48, reg_op]);
        code.extend_from_slice(&val.to_le_bytes());
    }

    fn emit_mov_m32_rcx_disp_imm32(code: &mut Vec<u8>, disp: u32, val: u32) {
        code.extend_from_slice(&[0xc7, 0x81]);
        code.extend_from_slice(&disp.to_le_bytes());
        code.extend_from_slice(&val.to_le_bytes());
    }

    fn emit_serial_imm(code: &mut Vec<u8>, byte: u8) {
        code.extend_from_slice(&[0x66, 0xba, 0xf8, 0x03]); // mov dx, 0x3f8
        code.extend_from_slice(&[0xb0, byte]); // mov al, byte
        code.push(0xee); // out dx, al
    }

    fn build_sibling_isolation_guest() -> Vec<u8> {
        let mut seg = vec![0u8; 0x9000];
        let pml4_off = 0x4000usize;
        write_extended_page_tables(&mut seg, pml4_off);

        // Virtio-console RX queue structures at 0x10_1000.
        let desc_off = 0x1000usize;
        let avail_off = 0x1100usize;
        let used_off = 0x1200usize;
        let rx_buf_off = 0x1300usize;
        let desc_addr = SEG_BASE + desc_off as u64;
        let avail_addr = SEG_BASE + avail_off as u64;
        let used_addr = SEG_BASE + used_off as u64;
        let rx_buf_addr = SEG_BASE + rx_buf_off as u64;

        // Pre-populate RX descriptor 0 (writable, 16 bytes) and avail.idx = 1.
        seg[desc_off..desc_off + 8].copy_from_slice(&rx_buf_addr.to_le_bytes());
        seg[desc_off + 8..desc_off + 12].copy_from_slice(&16u32.to_le_bytes());
        seg[desc_off + 12..desc_off + 14].copy_from_slice(&2u16.to_le_bytes()); // VIRTQ_DESC_F_WRITE
        seg[avail_off + 2..avail_off + 4].copy_from_slice(&1u16.to_le_bytes()); // avail.idx = 1
        seg[avail_off + 4..avail_off + 6].copy_from_slice(&0u16.to_le_bytes()); // avail.ring[0] = 0

        let console_base = virtio_mmio_addr(0).expect("console mmio").raw();
        let mut code = Vec::new();
        // Switch CR3 to extended page tables covering 0xd000_0000 MMIO.
        emit_mov_r64_imm64(&mut code, 0xb8, SEG_BASE + pml4_off as u64);
        code.extend_from_slice(&[0x0f, 0x22, 0xd8]); // mov cr3, rax

        // Write initial target & sentinel patterns before snapshot.
        emit_mov_r64_imm64(&mut code, 0xbe, TARGET_ADDR);
        emit_mov_r64_imm64(&mut code, 0xb8, 0x1111_2222_3333_4444);
        code.extend_from_slice(&[0x48, 0x89, 0x06]); // mov [rsi], rax
        emit_mov_r64_imm64(&mut code, 0xbe, SENTINEL_ADDR);
        emit_mov_r64_imm64(&mut code, 0xb8, 0xaaaa_bbbb_cccc_dddd);
        code.extend_from_slice(&[0x48, 0x89, 0x06]); // mov [rsi], rax

        // Activate virtio-mmio console RX queue 0 (polling, no interrupts).
        emit_mov_r64_imm64(&mut code, 0xb9, console_base);
        emit_mov_m32_rcx_disp_imm32(&mut code, 0x70, 1); // ACKNOWLEDGE
        emit_mov_m32_rcx_disp_imm32(&mut code, 0x70, 3); // | DRIVER
        emit_mov_m32_rcx_disp_imm32(&mut code, 0x24, 1); // DRIVER_FEATURES_SEL = 1
        emit_mov_m32_rcx_disp_imm32(&mut code, 0x20, 1); // VIRTIO_F_VERSION_1
        emit_mov_m32_rcx_disp_imm32(&mut code, 0x70, 11); // | FEATURES_OK
        emit_mov_m32_rcx_disp_imm32(&mut code, 0x30, 0); // QUEUE_SEL = 0 (RX)
        emit_mov_m32_rcx_disp_imm32(&mut code, 0x38, 2); // QUEUE_NUM = 2
        emit_mov_m32_rcx_disp_imm32(&mut code, 0x80, desc_addr as u32);
        emit_mov_m32_rcx_disp_imm32(&mut code, 0x84, (desc_addr >> 32) as u32);
        emit_mov_m32_rcx_disp_imm32(&mut code, 0x90, avail_addr as u32);
        emit_mov_m32_rcx_disp_imm32(&mut code, 0x94, (avail_addr >> 32) as u32);
        emit_mov_m32_rcx_disp_imm32(&mut code, 0xa0, used_addr as u32);
        emit_mov_m32_rcx_disp_imm32(&mut code, 0xa4, (used_addr >> 32) as u32);
        emit_mov_m32_rcx_disp_imm32(&mut code, 0x44, 1); // QUEUE_READY = 1
        emit_mov_m32_rcx_disp_imm32(&mut code, 0x70, 15); // | DRIVER_OK
        emit_mov_m32_rcx_disp_imm32(&mut code, 0x50, 0); // QUEUE_NOTIFY = 0

        // Signal ready to snapshot on serial 0x3f8.
        emit_serial_imm(&mut code, b'R');

        // Poll used.idx until host delivers a 1-byte command over console RX.
        emit_mov_r64_imm64(&mut code, 0xbb, used_addr + 2);
        code.extend_from_slice(&[0x66, 0x8b, 0x03]); // mov ax, [rbx]
        code.extend_from_slice(&[0x66, 0x85, 0xc0]); // test ax, ax
        code.extend_from_slice(&[0x74, 0xf8]); // jz -8

        // Read command byte, compose 64-bit value, write to TARGET_ADDR, read back, emit.
        emit_mov_r64_imm64(&mut code, 0xbf, rx_buf_addr);
        code.extend_from_slice(&[0x0f, 0xb6, 0x07]); // movzx eax, byte ptr [rdi]
        emit_mov_r64_imm64(&mut code, 0xba, 0x5544_3322_1100_0000);
        code.extend_from_slice(&[0x48, 0x09, 0xd0]); // or rax, rdx
        emit_mov_r64_imm64(&mut code, 0xbe, TARGET_ADDR);
        code.extend_from_slice(&[0x48, 0x89, 0x06]); // mov [rsi], rax
        code.extend_from_slice(&[0x48, 0x8b, 0x06]); // mov rax, [rsi]
        code.extend_from_slice(&[0x88, 0xc3]); // mov bl, al
        emit_serial_imm(&mut code, b'D');
        code.extend_from_slice(&[0x88, 0xd8]); // mov al, bl
        code.push(0xee); // out dx, al
        code.extend_from_slice(&[0xeb, 0xfe]); // jmp -2

        seg[..code.len()].copy_from_slice(&code);
        build_single_seg_elf(SEG_BASE, SEG_BASE, &seg)
    }

    fn build_two_region_guest() -> Vec<u8> {
        let mut seg = vec![0u8; 0x9000];
        let pml4_off = 0x4000usize;
        write_extended_page_tables(&mut seg, pml4_off);

        let mut code = Vec::new();
        // Switch CR3 to extended page tables covering 0xcfff_f000 and 0x1_0000_0000.
        emit_mov_r64_imm64(&mut code, 0xb8, SEG_BASE + pml4_off as u64);
        code.extend_from_slice(&[0x0f, 0x22, 0xd8]); // mov cr3, rax

        emit_serial_imm(&mut code, b'R');

        // Spin on trigger byte at SEG_BASE + TRIGGER_OFF until non-zero.
        emit_mov_r64_imm64(&mut code, 0xbb, SEG_BASE + TRIGGER_OFF as u64);
        code.extend_from_slice(&[0x8a, 0x03]); // mov al, [rbx]
        code.extend_from_slice(&[0x84, 0xc0]); // test al, al
        code.extend_from_slice(&[0x74, 0xfa]); // jz -6

        // Read last page of region 0 (0xcfff_f000) and emit on 0x3f8.
        emit_mov_r64_imm64(&mut code, 0xbe, MMIO_WINDOW_START - 0x1000);
        code.extend_from_slice(&[0x66, 0xba, 0xf8, 0x03]); // mov dx, 0x3f8
        code.extend_from_slice(&[0x8a, 0x06]); // mov al, [rsi]
        code.push(0xee); // out dx, al

        // Read first page of region 1 (0x1_0000_0000) and emit on 0x3f8.
        emit_mov_r64_imm64(&mut code, 0xbe, HIGH_RAM_START.raw());
        code.extend_from_slice(&[0x8a, 0x06]); // mov al, [rsi]
        code.push(0xee); // out dx, al

        // Write a 64-bit value into region 1 at 0x1_0000_1000.
        emit_mov_r64_imm64(&mut code, 0xbe, HIGH_RAM_START.raw() + 0x1000);
        emit_mov_r64_imm64(&mut code, 0xb8, 0x7766_5544_3322_1100);
        code.extend_from_slice(&[0x48, 0x89, 0x06]); // mov [rsi], rax

        emit_serial_imm(&mut code, b'!');
        code.extend_from_slice(&[0xeb, 0xfe]); // jmp -2

        seg[..code.len()].copy_from_slice(&code);
        build_single_seg_elf(SEG_BASE, SEG_BASE, &seg)
    }

    pub(super) fn run_mapped_restore_isolates_siblings_and_matches_reader() {
        if !require_kvm() {
            return;
        }
        let tmp = MappedTempDir::new("siblings");
        let img_path = tmp.path().join("ram.img");

        let elf = build_sibling_isolation_guest();
        let mut orig = StopOnDrop(
            X86_64Machine::start(make_cfg(MIN_RAM_BYTES), &mut Cursor::new(&elf))
                .expect("start original guest"),
        );
        assert!(
            orig.0.wait_serial(b"R", Instant::now() + DEADLINE),
            "original guest did not reach ready marker"
        );
        orig.0.pause().expect("pause original guest");
        let state = orig.0.save_state().expect("save_state");
        {
            let mut img_file = File::create(&img_path).expect("create ram.img");
            orig.0.save_ram(&mut img_file).expect("save_ram to file");
            img_file.flush().expect("flush ram.img");
        }
        assert_eq!(orig.0.stop(), MachineExit::Stopped);
        drop(orig);

        let original_bytes = fs::read(&img_path).expect("read original image");
        assert_eq!(original_bytes.len() as u64, MIN_RAM_BYTES);
        let img_fd = File::open(&img_path).expect("open image ro");
        let whole_piece = [RamPiece {
            image_offset: 0,
            file: img_fd.as_fd(),
            file_offset: 0,
            len: MIN_RAM_BYTES,
        }];

        // Restore two sibling machines concurrently from the same image file.
        let mut mach_a = StopOnDrop(
            X86_64Machine::restore_mapped(make_cfg(MIN_RAM_BYTES), &state, &whole_piece)
                .expect("restore_mapped A")
                .start()
                .expect("start A"),
        );
        let mut mach_b = StopOnDrop(
            X86_64Machine::restore_mapped(make_cfg(MIN_RAM_BYTES), &state, &whole_piece)
                .expect("restore_mapped B")
                .start()
                .expect("start B"),
        );

        assert_eq!(mach_a.0.write_console_input(b"A"), 1);
        assert_eq!(mach_b.0.write_console_input(b"B"), 1);
        assert!(
            mach_a.0.wait_serial(b"DA", Instant::now() + DEADLINE),
            "machine A did not emit read-back byte"
        );
        assert!(
            mach_b.0.wait_serial(b"DB", Instant::now() + DEADLINE),
            "machine B did not emit read-back byte"
        );

        mach_a.0.pause().expect("pause A");
        mach_b.0.pause().expect("pause B");

        let mut val_a = [0u8; 8];
        let mut val_b = [0u8; 8];
        mach_a
            .0
            .read_guest_memory(GuestAddress(TARGET_ADDR), &mut val_a)
            .expect("read A target");
        mach_b
            .0
            .read_guest_memory(GuestAddress(TARGET_ADDR), &mut val_b)
            .expect("read B target");
        assert_eq!(
            u64::from_le_bytes(val_a),
            0x5544_3322_1100_0000 | u64::from(b'A')
        );
        assert_eq!(
            u64::from_le_bytes(val_b),
            0x5544_3322_1100_0000 | u64::from(b'B')
        );

        // Save RAM of A after its write and verify it reflects A's write and matches original elsewhere.
        let mut saved_a = Vec::new();
        mach_a.0.save_ram(&mut saved_a).expect("save_ram of A");
        assert_eq!(saved_a.len() as u64, MIN_RAM_BYTES);
        let target_off = TARGET_ADDR as usize;
        assert_eq!(
            &saved_a[target_off..target_off + 8],
            &(0x5544_3322_1100_0000u64 | u64::from(b'A')).to_le_bytes()
        );
        let sentinel_off = SENTINEL_ADDR as usize;
        assert_eq!(
            &saved_a[sentinel_off..sentinel_off + 8],
            &original_bytes[sentinel_off..sentinel_off + 8]
        );
        assert_eq!(
            &saved_a[SEG_BASE as usize..SEG_BASE as usize + 64],
            &original_bytes[SEG_BASE as usize..SEG_BASE as usize + 64]
        );

        assert_eq!(mach_a.0.stop(), MachineExit::Stopped);
        assert_eq!(mach_b.0.stop(), MachineExit::Stopped);
        drop(mach_a);
        drop(mach_b);

        // Backing image file is byte-for-byte unchanged after both siblings ran and stopped.
        assert_eq!(
            fs::read(&img_path).expect("re-read image"),
            original_bytes,
            "backing image file was modified by restored siblings"
        );

        // Mapped restore and reader restore from the same image reach the same guest-visible result.
        let mut reader_file = File::open(&img_path).expect("open image for reader");
        let mut mach_reader = StopOnDrop(
            X86_64Machine::restore(make_cfg(MIN_RAM_BYTES), &state, &mut reader_file)
                .expect("reader restore")
                .start()
                .expect("start reader"),
        );
        let mut mach_mapped = StopOnDrop(
            X86_64Machine::restore_mapped(make_cfg(MIN_RAM_BYTES), &state, &whole_piece)
                .expect("mapped restore")
                .start()
                .expect("start mapped"),
        );
        assert_eq!(mach_reader.0.write_console_input(b"Z"), 1);
        assert_eq!(mach_mapped.0.write_console_input(b"Z"), 1);
        assert!(mach_reader.0.wait_serial(b"DZ", Instant::now() + DEADLINE));
        assert!(mach_mapped.0.wait_serial(b"DZ", Instant::now() + DEADLINE));
        mach_reader.0.pause().expect("pause reader");
        mach_mapped.0.pause().expect("pause mapped");
        let mut r_val = [0u8; 8];
        let mut m_val = [0u8; 8];
        mach_reader
            .0
            .read_guest_memory(GuestAddress(TARGET_ADDR), &mut r_val)
            .expect("read reader target");
        mach_mapped
            .0
            .read_guest_memory(GuestAddress(TARGET_ADDR), &mut m_val)
            .expect("read mapped target");
        assert_eq!(r_val, m_val);
        assert_eq!(mach_reader.0.stop(), MachineExit::Stopped);
        assert_eq!(mach_mapped.0.stop(), MachineExit::Stopped);
    }

    pub(super) fn run_mapped_restore_spans_two_regions_over_sparse_image() {
        if !require_kvm() {
            return;
        }
        let ram_bytes = MMIO_WINDOW_START + RAM_ALIGN;
        let tmp = MappedTempDir::new("two-regions");
        let img_path = tmp.path().join("sparse.img");

        let elf = build_two_region_guest();
        let mut orig = StopOnDrop(
            X86_64Machine::start(make_cfg(ram_bytes), &mut Cursor::new(&elf))
                .expect("start two-region guest"),
        );
        assert!(
            orig.0.wait_serial(b"R", Instant::now() + DEADLINE),
            "two-region guest did not reach ready marker"
        );
        orig.0.pause().expect("pause two-region guest");
        let state = orig.0.save_state().expect("save_state two-region");

        // Build a sparse image covering low boot/code pages plus boundary pages in both regions.
        let mut low_head = vec![0u8; 0x12_0000];
        orig.0
            .read_guest_memory(GuestAddress(0), &mut low_head)
            .expect("read low head");
        low_head[SEG_BASE as usize + TRIGGER_OFF] = 1;
        assert_eq!(orig.0.stop(), MachineExit::Stopped);
        drop(orig);

        {
            let mut f = OpenOptions::new()
                .create(true)
                .truncate(true)
                .read(true)
                .write(true)
                .open(&img_path)
                .expect("create sparse.img");
            f.set_len(ram_bytes).expect("set_len sparse.img");
            f.seek(SeekFrom::Start(0)).expect("seek 0");
            f.write_all(&low_head).expect("write low head");
            // Last page of region 0 (GPA 0xcfff_f000 == image offset 0xcfff_f000).
            f.seek(SeekFrom::Start(MMIO_WINDOW_START - 0x1000))
                .expect("seek region 0 end");
            f.write_all(b"L").expect("write region 0 marker");
            // First page of region 1 (GPA 0x1_0000_0000 == image offset 0xd000_0000).
            f.seek(SeekFrom::Start(MMIO_WINDOW_START))
                .expect("seek region 1 start");
            f.write_all(b"H").expect("write region 1 marker");
            f.flush().expect("flush sparse.img");
        }

        let img_fd = File::open(&img_path).expect("open sparse.img ro");
        let piece = [RamPiece {
            image_offset: 0,
            file: img_fd.as_fd(),
            file_offset: 0,
            len: ram_bytes,
        }];
        let mut restored = StopOnDrop(
            X86_64Machine::restore_mapped(make_cfg(ram_bytes), &state, &piece)
                .expect("restore_mapped two-region")
                .start()
                .expect("start two-region restored"),
        );
        assert!(
            restored.0.wait_serial(b"LH!", Instant::now() + DEADLINE),
            "two-region restored guest did not read both regions (serial={:?})",
            String::from_utf8_lossy(&restored.0.serial_output().snapshot())
        );
        restored.0.pause().expect("pause restored two-region");
        let mut high_val = [0u8; 8];
        restored
            .0
            .read_guest_memory(GuestAddress(HIGH_RAM_START.raw() + 0x1000), &mut high_val)
            .expect("read region 1 write");
        assert_eq!(u64::from_le_bytes(high_val), 0x7766_5544_3322_1100);
        assert_eq!(restored.0.stop(), MachineExit::Stopped);
        drop(restored);

        // Confirm the sparse file at region 1's written page (image offset 0xd000_1000) stayed zero.
        let mut verify = File::open(&img_path).expect("re-open sparse.img");
        verify
            .seek(SeekFrom::Start(MMIO_WINDOW_START + 0x1000))
            .expect("seek verify");
        let mut disk_bytes = [0xffu8; 8];
        std::io::Read::read_exact(&mut verify, &mut disk_bytes).expect("read disk bytes");
        assert_eq!(disk_bytes, [0u8; 8]);
    }

    pub(super) fn run_mapped_restore_refuses_invalid_pieces() {
        if !require_kvm() {
            return;
        }
        let ps = dirty_page_bytes();
        let tmp = MappedTempDir::new("refusals");
        let small_path = tmp.path().join("small.img");
        {
            let f = File::create(&small_path).expect("create small.img");
            f.set_len(4 * ps).expect("set_len small.img");
        }
        let small_fd = File::open(&small_path).expect("open small.img");
        let dir_fd = File::open(tmp.path()).expect("open dir");

        // Obtain a valid saved state blob so piece validation itself is exercised.
        let elf = build_two_region_guest();
        let mut orig = StopOnDrop(
            X86_64Machine::start(make_cfg(MIN_RAM_BYTES), &mut Cursor::new(&elf))
                .expect("start guest for state"),
        );
        assert!(orig.0.wait_serial(b"R", Instant::now() + DEADLINE));
        orig.0.pause().expect("pause");
        let state = orig.0.save_state().expect("save_state");
        assert_eq!(orig.0.stop(), MachineExit::Stopped);
        drop(orig);

        assert_eq!(
            X86_64Machine::restore_mapped(
                make_cfg(MIN_RAM_BYTES),
                &state,
                &[RamPiece {
                    image_offset: 0,
                    file: small_fd.as_fd(),
                    file_offset: 0,
                    len: 0,
                }],
            )
            .err(),
            Some(Error::RamPieceEmpty)
        );

        assert_eq!(
            X86_64Machine::restore_mapped(
                make_cfg(MIN_RAM_BYTES),
                &state,
                &[RamPiece {
                    image_offset: 1,
                    file: small_fd.as_fd(),
                    file_offset: 0,
                    len: ps,
                }],
            )
            .err(),
            Some(Error::RamPieceNotAligned {
                field: "image_offset",
                value: 1,
                align: ps,
            })
        );

        assert_eq!(
            X86_64Machine::restore_mapped(
                make_cfg(MIN_RAM_BYTES),
                &state,
                &[RamPiece {
                    image_offset: 0,
                    file: small_fd.as_fd(),
                    file_offset: 1,
                    len: ps,
                }],
            )
            .err(),
            Some(Error::RamPieceNotAligned {
                field: "file_offset",
                value: 1,
                align: ps,
            })
        );

        assert_eq!(
            X86_64Machine::restore_mapped(
                make_cfg(MIN_RAM_BYTES),
                &state,
                &[RamPiece {
                    image_offset: 0,
                    file: small_fd.as_fd(),
                    file_offset: 0,
                    len: ps + 1,
                }],
            )
            .err(),
            Some(Error::RamPieceNotAligned {
                field: "len",
                value: ps + 1,
                align: ps,
            })
        );

        assert_eq!(
            X86_64Machine::restore_mapped(
                make_cfg(MIN_RAM_BYTES),
                &state,
                &[RamPiece {
                    image_offset: MIN_RAM_BYTES - ps,
                    file: small_fd.as_fd(),
                    file_offset: 0,
                    len: 2 * ps,
                }],
            )
            .err(),
            Some(Error::RamPieceOutOfBounds {
                image_offset: MIN_RAM_BYTES - ps,
                len: 2 * ps,
                ram_bytes: MIN_RAM_BYTES,
            })
        );

        assert_eq!(
            X86_64Machine::restore_mapped(
                make_cfg(MIN_RAM_BYTES),
                &state,
                &[
                    RamPiece {
                        image_offset: 0,
                        file: small_fd.as_fd(),
                        file_offset: 0,
                        len: 2 * ps,
                    },
                    RamPiece {
                        image_offset: ps,
                        file: small_fd.as_fd(),
                        file_offset: 0,
                        len: 2 * ps,
                    },
                ],
            )
            .err(),
            Some(Error::RamPieceOverlap)
        );

        assert_eq!(
            X86_64Machine::restore_mapped(
                make_cfg(MIN_RAM_BYTES),
                &state,
                &[RamPiece {
                    image_offset: 0,
                    file: small_fd.as_fd(),
                    file_offset: 3 * ps,
                    len: 2 * ps,
                }],
            )
            .err(),
            Some(Error::RamPieceFileTooShort {
                file_offset: 3 * ps,
                len: 2 * ps,
                file_len: 4 * ps,
            })
        );

        assert_eq!(
            X86_64Machine::restore_mapped(
                make_cfg(MIN_RAM_BYTES),
                &state,
                &[RamPiece {
                    image_offset: 0,
                    file: dir_fd.as_fd(),
                    file_offset: 0,
                    len: ps,
                }],
            )
            .err(),
            Some(Error::RamPieceNotRegularFile)
        );
    }
}

/// Restoring two machines from one RAM image via `restore_mapped` isolates guest writes from each
/// other and from the backing file, preserves writes in `save_ram`, and reaches the same
/// guest-visible result as reader-based `restore`.
#[test]
fn mapped_restore_isolates_siblings_preserves_image_and_matches_reader() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid mapped-restore test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    mapped_restore_tests::run_mapped_restore_isolates_siblings_and_matches_reader();
}

/// Restoring a sparse RAM image larger than `MMIO_WINDOW_START` via `restore_mapped` splits a
/// whole-image piece across both x86-64 RAM regions and keeps writes above 4 GiB private.
#[test]
fn mapped_restore_spans_two_regions_over_sparse_image() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid two-region mapped-restore test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    mapped_restore_tests::run_mapped_restore_spans_two_regions_over_sparse_image();
}

/// `restore_mapped` refuses unaligned, zero-length, out-of-bounds, overlapping, non-regular, and
/// past-EOF pieces with named errors before mapping memory.
#[test]
fn mapped_restore_refuses_invalid_pieces_before_mapping() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid mapped-restore refusal test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    mapped_restore_tests::run_mapped_restore_refuses_invalid_pieces();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod serial_restore_test {
    use std::fs::{File, OpenOptions};
    use std::io::{Cursor, Seek as _, SeekFrom};
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_vivid::console;
    use rvisor_vivid::mmio::{
        REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL, REG_QUEUE_DESC_HIGH, REG_QUEUE_DESC_LOW,
        REG_QUEUE_DEVICE_HIGH, REG_QUEUE_DEVICE_LOW, REG_QUEUE_DRIVER_HIGH, REG_QUEUE_DRIVER_LOW,
        REG_QUEUE_NOTIFY, REG_QUEUE_NUM, REG_QUEUE_READY, REG_QUEUE_SEL, REG_STATUS,
        STATUS_ACKNOWLEDGE, STATUS_DRIVER, STATUS_DRIVER_OK, STATUS_FEATURES_OK,
    };
    use rvisor_vivid::queue::VIRTQ_DESC_F_WRITE;
    use rvisor_vivid::x86_64::layout::virtio_mmio_addr;
    use rvisor_vivid::x86_64::{ConsoleConfig, MachineConfig, MachineExit, X86_64Machine};
    use rvisor_vivid::{EM_X86_64, GuestAddress};

    use super::{TempDir, x86_64_machine_tests};

    const DEADLINE: Duration = Duration::from_secs(10);
    const MIN_RAM_BYTES: u64 = 32 * 1024 * 1024;
    const EXPECTED_DLL: u8 = 0x34;
    const EXPECTED_DLM: u8 = 0x12;
    const EXPECTED_IER: u8 = 0x09;
    const EXPECTED_IIR: u8 = 0xc1;
    const EXPECTED_LCR: u8 = 0x1b;
    const EXPECTED_MCR: u8 = 0x15;
    const EXPECTED_MSR: u8 = 0x60;
    const EXPECTED_SCR: u8 = 0xee;

    struct MachineGuard(Option<X86_64Machine>);

    impl MachineGuard {
        fn new(machine: X86_64Machine) -> Self {
            Self(Some(machine))
        }

        fn as_ref(&self) -> &X86_64Machine {
            self.0.as_ref().expect("machine still alive")
        }

        fn as_mut(&mut self) -> &mut X86_64Machine {
            self.0.as_mut().expect("machine still alive")
        }

        fn stop(mut self) -> MachineExit {
            self.0.take().expect("machine still alive").stop()
        }
    }

    impl Drop for MachineGuard {
        fn drop(&mut self) {
            if let Some(mut machine) = self.0.take() {
                let _ = machine.stop();
            }
        }
    }

    fn push_mov_m32_rax_disp_imm32(code: &mut Vec<u8>, disp: u32, imm: u32) {
        code.extend_from_slice(&[0xc7, 0x80]);
        code.extend_from_slice(&disp.to_le_bytes());
        code.extend_from_slice(&imm.to_le_bytes());
    }

    fn push_out_imm8(code: &mut Vec<u8>, port: u16, val: u8) {
        code.extend_from_slice(&[0x66, 0xba]);
        code.extend_from_slice(&port.to_le_bytes());
        code.extend_from_slice(&[0xb0, val, 0xee]);
    }

    fn push_in_store_rdi(code: &mut Vec<u8>, port: u16, offset: u8) {
        code.extend_from_slice(&[0x66, 0xba]);
        code.extend_from_slice(&port.to_le_bytes());
        code.extend_from_slice(&[0xec, 0x88, 0x47, offset]);
    }

    fn build_serial_guest_elf(con_base: u64) -> (Vec<u8>, u64) {
        const SEG_BASE: u64 = 0x20_0000;
        const SEG_LEN: usize = 0x9000;
        const CODE_OFF: usize = 0x0000;
        const PML4_OFF: usize = 0x1000;
        const PDPT_OFF: usize = 0x2000;
        const PD0_OFF: usize = 0x3000;
        const PD3_OFF: usize = 0x4000;
        const DATA_OFF: usize = 0x5000;
        const RX_DESC_OFF: usize = 0x6000;
        const RX_AVAIL_OFF: usize = 0x7000;
        const RX_USED_OFF: usize = 0x8000;

        const CODE_ADDR: u64 = SEG_BASE + CODE_OFF as u64;
        const PML4_ADDR: u64 = SEG_BASE + PML4_OFF as u64;
        const PDPT_ADDR: u64 = SEG_BASE + PDPT_OFF as u64;
        const PD0_ADDR: u64 = SEG_BASE + PD0_OFF as u64;
        const PD3_ADDR: u64 = SEG_BASE + PD3_OFF as u64;
        const READY_ADDR: u64 = SEG_BASE + DATA_OFF as u64;
        const REPORT_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x10;
        const HEX_TABLE_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x20;
        const RX_BUF_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x100;
        const RX_DESC_ADDR: u64 = SEG_BASE + RX_DESC_OFF as u64;
        const RX_AVAIL_ADDR: u64 = SEG_BASE + RX_AVAIL_OFF as u64;
        const RX_USED_ADDR: u64 = SEG_BASE + RX_USED_OFF as u64;
        const Q_SIZE: u32 = console::DEFAULT_INPUT_QUEUE_SIZE as u32;

        let mut seg = vec![0u8; SEG_LEN];
        seg[PML4_OFF..PML4_OFF + 8].copy_from_slice(&(PDPT_ADDR | 0x3).to_le_bytes());
        seg[PDPT_OFF..PDPT_OFF + 8].copy_from_slice(&(PD0_ADDR | 0x3).to_le_bytes());
        seg[PDPT_OFF + 3 * 8..PDPT_OFF + 4 * 8].copy_from_slice(&(PD3_ADDR | 0x3).to_le_bytes());
        for i in 0u64..512 {
            let off0 = PD0_OFF + (i as usize) * 8;
            seg[off0..off0 + 8].copy_from_slice(&((i * (2 * 1024 * 1024)) | 0x83).to_le_bytes());
            let off3 = PD3_OFF + (i as usize) * 8;
            seg[off3..off3 + 8]
                .copy_from_slice(&((0xc000_0000 + i * (2 * 1024 * 1024)) | 0x93).to_le_bytes());
        }

        seg[DATA_OFF + 0x20..DATA_OFF + 0x30].copy_from_slice(b"0123456789abcdef");

        seg[RX_DESC_OFF..RX_DESC_OFF + 8].copy_from_slice(&RX_BUF_ADDR.to_le_bytes());
        seg[RX_DESC_OFF + 8..RX_DESC_OFF + 12].copy_from_slice(&16u32.to_le_bytes());
        seg[RX_DESC_OFF + 12..RX_DESC_OFF + 14].copy_from_slice(&VIRTQ_DESC_F_WRITE.to_le_bytes());
        seg[RX_AVAIL_OFF + 2..RX_AVAIL_OFF + 4].copy_from_slice(&1u16.to_le_bytes());

        let mut code = Vec::new();
        code.extend_from_slice(&[0x48, 0xb8]);
        code.extend_from_slice(&PML4_ADDR.to_le_bytes());
        code.extend_from_slice(&[0x0f, 0x22, 0xd8]); // mov cr3, rax

        code.extend_from_slice(&[0x48, 0xb8]);
        code.extend_from_slice(&con_base.to_le_bytes());
        push_mov_m32_rax_disp_imm32(&mut code, REG_STATUS as u32, 0);
        push_mov_m32_rax_disp_imm32(&mut code, REG_STATUS as u32, STATUS_ACKNOWLEDGE);
        push_mov_m32_rax_disp_imm32(
            &mut code,
            REG_STATUS as u32,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER,
        );
        push_mov_m32_rax_disp_imm32(&mut code, REG_DRIVER_FEATURES_SEL as u32, 0);
        push_mov_m32_rax_disp_imm32(&mut code, REG_DRIVER_FEATURES as u32, 0);
        push_mov_m32_rax_disp_imm32(&mut code, REG_DRIVER_FEATURES_SEL as u32, 1);
        push_mov_m32_rax_disp_imm32(&mut code, REG_DRIVER_FEATURES as u32, 1);
        push_mov_m32_rax_disp_imm32(
            &mut code,
            REG_STATUS as u32,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        );
        push_mov_m32_rax_disp_imm32(&mut code, REG_QUEUE_SEL as u32, 0);
        push_mov_m32_rax_disp_imm32(&mut code, REG_QUEUE_NUM as u32, Q_SIZE);
        push_mov_m32_rax_disp_imm32(&mut code, REG_QUEUE_DESC_LOW as u32, RX_DESC_ADDR as u32);
        push_mov_m32_rax_disp_imm32(
            &mut code,
            REG_QUEUE_DESC_HIGH as u32,
            (RX_DESC_ADDR >> 32) as u32,
        );
        push_mov_m32_rax_disp_imm32(&mut code, REG_QUEUE_DRIVER_LOW as u32, RX_AVAIL_ADDR as u32);
        push_mov_m32_rax_disp_imm32(
            &mut code,
            REG_QUEUE_DRIVER_HIGH as u32,
            (RX_AVAIL_ADDR >> 32) as u32,
        );
        push_mov_m32_rax_disp_imm32(&mut code, REG_QUEUE_DEVICE_LOW as u32, RX_USED_ADDR as u32);
        push_mov_m32_rax_disp_imm32(
            &mut code,
            REG_QUEUE_DEVICE_HIGH as u32,
            (RX_USED_ADDR >> 32) as u32,
        );
        push_mov_m32_rax_disp_imm32(&mut code, REG_QUEUE_READY as u32, 1);
        push_mov_m32_rax_disp_imm32(
            &mut code,
            REG_STATUS as u32,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        );
        push_mov_m32_rax_disp_imm32(&mut code, REG_QUEUE_NOTIFY as u32, 0);

        // Put every saved 8250 field into a non-reset state before pausing.
        push_out_imm8(&mut code, 0x3fb, 0x80 | EXPECTED_LCR);
        push_out_imm8(&mut code, 0x3f8, EXPECTED_DLL);
        push_out_imm8(&mut code, 0x3f9, EXPECTED_DLM);
        push_out_imm8(&mut code, 0x3fb, EXPECTED_LCR);
        push_out_imm8(&mut code, 0x3f9, EXPECTED_IER);
        push_out_imm8(&mut code, 0x3fa, 0x01);
        push_out_imm8(&mut code, 0x3fc, EXPECTED_MCR);
        push_out_imm8(&mut code, 0x3ff, EXPECTED_SCR);

        code.extend_from_slice(&[0x48, 0xb8]);
        code.extend_from_slice(&READY_ADDR.to_le_bytes());
        code.extend_from_slice(&[0x48, 0xc7, 0x00, 0x01, 0x00, 0x00, 0x00]); // mov qword [rax], 1

        code.extend_from_slice(&[0x48, 0xb8]);
        code.extend_from_slice(&(RX_USED_ADDR + 2).to_le_bytes());
        code.extend_from_slice(&[0x66, 0x83, 0x38, 0x00, 0x74, 0xfa]); // wait for RX used.idx != 0

        // Capture restored 8250 registers before clearing DLAB/LOOP to transmit.
        code.extend_from_slice(&[0x48, 0xbf]);
        code.extend_from_slice(&REPORT_ADDR.to_le_bytes());
        push_in_store_rdi(&mut code, 0x3fb, 0);
        push_in_store_rdi(&mut code, 0x3f9, 1);
        push_in_store_rdi(&mut code, 0x3fa, 2);
        push_in_store_rdi(&mut code, 0x3fc, 3);
        push_in_store_rdi(&mut code, 0x3fe, 4);
        push_in_store_rdi(&mut code, 0x3ff, 5);
        push_out_imm8(&mut code, 0x3f8, b'X'); // suppressed while MCR.LOOP is set
        push_out_imm8(&mut code, 0x3fb, 0x83);
        push_in_store_rdi(&mut code, 0x3f8, 6);
        push_in_store_rdi(&mut code, 0x3f9, 7);

        push_out_imm8(&mut code, 0x3fb, 0x03);
        push_out_imm8(&mut code, 0x3fc, 0x00);

        code.extend_from_slice(&[0x66, 0xba, 0xf8, 0x03]); // mov dx, 0x3f8
        for &b in b"S8250:" {
            code.extend_from_slice(&[0xb0, b, 0xee]);
        }

        code.extend_from_slice(&[0x48, 0xbe]);
        code.extend_from_slice(&HEX_TABLE_ADDR.to_le_bytes());
        code.extend_from_slice(&[0x31, 0xc9]); // xor ecx, ecx
        let loop_start = code.len();
        code.extend_from_slice(&[
            0x0f, 0xb6, 0x04, 0x0f, // movzx eax, byte ptr [rdi + rcx]
            0xc1, 0xe8, 0x04, // shr eax, 4
            0x8a, 0x04, 0x06, // mov al, byte ptr [rsi + rax]
            0xee, // out dx, al
            0x0f, 0xb6, 0x04, 0x0f, // movzx eax, byte ptr [rdi + rcx]
            0x83, 0xe0, 0x0f, // and eax, 0x0f
            0x8a, 0x04, 0x06, // mov al, byte ptr [rsi + rax]
            0xee, // out dx, al
            0x48, 0xff, 0xc1, // inc rcx
            0x48, 0x83, 0xf9, 0x08, // cmp rcx, 8
        ]);
        let rel = i8::try_from(loop_start as isize - (code.len() as isize + 2)).expect("rel8");
        code.extend_from_slice(&[0x72, rel as u8]); // jb loop_start
        code.extend_from_slice(&[0xb0, b'\n', 0xee, 0xfa, 0xf4, 0xeb, 0xfd]);

        assert!(code.len() <= 0x1000, "code size {}", code.len());
        seg[CODE_OFF..CODE_OFF + code.len()].copy_from_slice(&code);

        const EHDR_SIZE: usize = 64;
        const PHDR_SIZE: usize = 56;
        const PAYLOAD_OFF: usize = 0x200;
        let mut elf = vec![0u8; PAYLOAD_OFF + seg.len()];
        elf[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        elf[4] = 2;
        elf[5] = 1;
        elf[6] = 1;
        elf[16..18].copy_from_slice(&2u16.to_le_bytes());
        elf[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
        elf[20..24].copy_from_slice(&1u32.to_le_bytes());
        elf[24..32].copy_from_slice(&CODE_ADDR.to_le_bytes());
        elf[32..40].copy_from_slice(&(EHDR_SIZE as u64).to_le_bytes());
        elf[52..54].copy_from_slice(&(EHDR_SIZE as u16).to_le_bytes());
        elf[54..56].copy_from_slice(&(PHDR_SIZE as u16).to_le_bytes());
        elf[56..58].copy_from_slice(&1u16.to_le_bytes());
        elf[EHDR_SIZE..EHDR_SIZE + 4].copy_from_slice(&1u32.to_le_bytes());
        elf[EHDR_SIZE + 8..EHDR_SIZE + 16].copy_from_slice(&(PAYLOAD_OFF as u64).to_le_bytes());
        elf[EHDR_SIZE + 16..EHDR_SIZE + 24].copy_from_slice(&SEG_BASE.to_le_bytes());
        elf[EHDR_SIZE + 24..EHDR_SIZE + 32].copy_from_slice(&SEG_BASE.to_le_bytes());
        elf[EHDR_SIZE + 32..EHDR_SIZE + 40].copy_from_slice(&(seg.len() as u64).to_le_bytes());
        elf[EHDR_SIZE + 40..EHDR_SIZE + 48].copy_from_slice(&(seg.len() as u64).to_le_bytes());
        elf[PAYLOAD_OFF..PAYLOAD_OFF + seg.len()].copy_from_slice(&seg);

        (elf, READY_ADDR)
    }

    fn decode_hex_bytes(hex: &[u8]) -> Vec<u8> {
        let (pairs, rem) = hex.as_chunks::<2>();
        assert!(rem.is_empty(), "odd hex length: {hex:?}");
        pairs
            .iter()
            .map(|pair| {
                let s = std::str::from_utf8(pair).expect("hex ascii");
                u8::from_str_radix(s, 16).expect("hex byte")
            })
            .collect()
    }

    pub(super) fn run() {
        if !x86_64_machine_tests::kvm_available() {
            return;
        }
        let con_base = virtio_mmio_addr(0).expect("console mmio").raw();
        let (elf, ready_addr) = build_serial_guest_elf(con_base);
        let dir = TempDir::new("serial8250-restore");
        let ram_path = dir.path().join("ram.bin");

        let make_cfg = || MachineConfig {
            ram_bytes: MIN_RAM_BYTES,
            vcpus: 1,
            initrd: None,
            extra_cmdline: String::new(),
            console: ConsoleConfig {
                output_capacity: 4096,
                input_capacity: 4096,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: None,
            output_capacity: 4096,
            agent_channel: None,
            extra: Default::default(),
        };

        let mut machine = MachineGuard::new(
            X86_64Machine::start(make_cfg(), &mut Cursor::new(elf)).expect("start serial guest"),
        );

        let ready_deadline = Instant::now() + DEADLINE;
        loop {
            let mut flag = [0u8; 8];
            machine
                .as_ref()
                .read_guest_memory(GuestAddress(ready_addr), &mut flag)
                .expect("read ready flag");
            if u64::from_le_bytes(flag) == 1 {
                break;
            }
            assert!(
                Instant::now() < ready_deadline,
                "guest did not finish programming 8250 registers before deadline"
            );
            thread::sleep(Duration::from_millis(1));
        }

        machine.as_mut().pause().expect("pause serial guest");
        let state = machine.as_ref().save_state().expect("save_state");
        let mut ram_file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&ram_path)
            .expect("create ram.bin");
        machine.as_ref().save_ram(&mut ram_file).expect("save_ram");
        assert_eq!(machine.stop(), MachineExit::Stopped);

        ram_file.seek(SeekFrom::Start(0)).expect("rewind ram.bin");
        let mut ram_reader: File = ram_file;
        let restored = MachineGuard::new(
            X86_64Machine::restore(make_cfg(), &state, &mut ram_reader)
                .expect("restore serial guest")
                .start()
                .expect("start restored serial guest"),
        );

        assert_eq!(restored.as_ref().write_console_input(b"G"), 1);
        let report_deadline = Instant::now() + DEADLINE;
        assert!(
            restored.as_ref().wait_serial(b"\n", report_deadline),
            "restored guest did not emit 8250 report; got {:?}",
            String::from_utf8_lossy(&restored.as_ref().serial_output().snapshot())
        );

        let out = restored.as_ref().serial_output().snapshot();
        assert_eq!(restored.stop(), MachineExit::Stopped);

        let line = std::str::from_utf8(&out).expect("utf-8 serial report");
        let hex = line
            .strip_prefix("S8250:")
            .and_then(|s| s.strip_suffix('\n'))
            .unwrap_or_else(|| panic!("unexpected serial report framing: {line:?}"));
        let regs = decode_hex_bytes(hex.as_bytes());
        assert_eq!(
            regs.len(),
            8,
            "expected 8 reported register bytes: {line:?}"
        );
        assert_eq!(regs[0], EXPECTED_LCR, "LCR mismatch");
        assert_eq!(regs[1], EXPECTED_IER, "IER mismatch");
        assert_eq!(regs[2], EXPECTED_IIR, "IIR (FIFO enable) mismatch");
        assert_eq!(regs[3], EXPECTED_MCR, "MCR mismatch");
        assert_eq!(regs[4], EXPECTED_MSR, "MSR (loopback from MCR) mismatch");
        assert_eq!(regs[5], EXPECTED_SCR, "SCR mismatch");
        assert_eq!(regs[6], EXPECTED_DLL, "DLL mismatch");
        assert_eq!(regs[7], EXPECTED_DLM, "DLM mismatch");
    }
}

/// A hand-assembled guest programs every saved 8250 register away from its reset value, pauses,
/// saves, and after restore reads each register back and reports it over the serial port.
#[test]
fn restore_keeps_serial_8250_register_state() {
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    eprintln!("skipping x86-64 Vivid serial restore test on non-x86_64 Linux target");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    serial_restore_test::run();
}
