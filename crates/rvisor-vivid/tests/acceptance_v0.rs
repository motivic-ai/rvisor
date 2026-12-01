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
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rvisor_kernel_core::Host;
use rvisor_kernel_platform::{BackingRegistry, GuestRam, LinuxHost};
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
    ) -> Result<(), Error> {
        {
            let mut st = self.stats.lock().expect("stats lock");
            st.notify_count += 1;
        }
        let Some(q) = queues.get_mut(queue) else {
            return Ok(());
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
        Ok(())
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

/// A guest that floods console output faster than the host reads it, or submits the largest
/// descriptor chains the queue allows, does not grow the monitor's memory past a bound fixed when
/// the device was configured.
#[test]
#[ignore = "acceptance: V0 bounded monitor memory"]
fn guest_cannot_grow_monitor_memory_without_bound() {
    unimplemented!()
}

/// Bytes the guest writes to the console reach the host side in order, and bytes the host writes
/// reach the guest, on each of two console devices independently.
#[test]
#[ignore = "acceptance: V0 virtio console"]
fn console_carries_bytes_both_ways_on_two_independent_devices() {
    unimplemented!()
}

/// Reads, writes and flushes against a backing file return the file's bytes and persist the
/// guest's, including a request that spans several descriptors.
#[test]
#[ignore = "acceptance: V0 virtio block"]
fn block_device_reads_writes_and_flushes_a_backing_file() {
    unimplemented!()
}

/// A request past the end of the disk, or a write to a read-only disk, completes with an error
/// status and changes nothing.
#[test]
#[ignore = "acceptance: V0 virtio block bounds"]
fn block_device_refuses_requests_outside_the_disk_or_against_read_only() {
    unimplemented!()
}

/// With a running vCPU (this one needs `/dev/kvm`): a guest write to a queue's notify register
/// is handled by the device and answered with an interrupt the guest observes, while the thread
/// that runs the vCPU sees no exit for either.
#[test]
#[ignore = "acceptance: V0 notification without exits"]
fn queue_notifications_and_interrupts_bypass_the_vcpu_thread() {
    unimplemented!()
}

/// The pinned guest kernel boots from an uncompressed image to user space on the virtio console,
/// with the root filesystem on the virtio block device.
#[test]
#[ignore = "acceptance: V0 Linux direct boot"]
fn linux_boots_to_user_space_with_its_root_on_virtio_block() {
    unimplemented!()
}

/// With more than one vCPU configured, the guest reports every processor online.
#[test]
#[ignore = "acceptance: V0 multiprocessor guest"]
fn every_configured_vcpu_comes_online_in_the_guest() {
    unimplemented!()
}

/// A command sent over the agent channel runs in the guest; its output and exit status come back.
#[test]
#[ignore = "acceptance: V0 guest exec"]
fn exec_through_the_agent_channel_returns_output_and_exit_status() {
    unimplemented!()
}

/// A guest reset ends the machine loop with a result that says so. So does a guest power-off, with a
/// different result, on a machine that has a way for the guest to ask for one.
#[test]
#[ignore = "acceptance: V0 power-off and reset"]
fn guest_reset_and_power_off_are_reported_distinctly() {
    unimplemented!()
}

/// A guest that faults beyond recovery (a triple fault on x86-64) ends the machine loop with an
/// error. So does a kernel image whose segments fall outside guest RAM, overlap each other or the
/// boot data, or overflow an address: it is refused before any vCPU runs. Neither panics or hangs.
#[test]
#[ignore = "acceptance: V0 fatal guest exit and malformed image"]
fn fatal_guest_exit_and_malformed_kernel_image_end_with_an_error() {
    unimplemented!()
}

/// After pause returns, the guest makes no progress and no device writes guest RAM: a counter the
/// guest increments and the contents of an in-flight request's buffers stay unchanged for as long
/// as the machine is paused, and the machine can be saved. Resume continues the guest with nothing
/// lost: every request that was in flight completes exactly once.
#[test]
#[ignore = "acceptance: V0 pause and resume"]
fn pause_stops_every_vcpu_and_device_and_resume_continues() {
    unimplemented!()
}

/// A process in the guest holding a value in memory and a file open at an offset continues after
/// the machine is saved, destroyed, rebuilt from the stored configuration and restored.
#[test]
#[ignore = "acceptance: V0 snapshot and restore"]
fn snapshot_and_restore_keep_guest_memory_and_an_open_file_offset() {
    unimplemented!()
}

/// Restoring saved state into a machine built from a different configuration is refused before
/// any guest state is set.
#[test]
#[ignore = "acceptance: V0 restore configuration check"]
fn restore_into_a_differently_configured_machine_is_refused() {
    unimplemented!()
}

/// Restore into a machine whose vCPUs have already run is refused. Saved state that is truncated
/// at any point, carries an unknown version, or has had any single byte of its device state changed
/// is either refused or restores a machine that still upholds every bound in this file; it never
/// panics.
#[test]
#[ignore = "acceptance: V0 restore refuses used machines and corrupt state"]
fn restore_refuses_a_machine_that_has_run_and_survives_corrupt_state() {
    unimplemented!()
}
