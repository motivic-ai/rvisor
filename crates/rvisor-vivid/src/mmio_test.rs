use super::*;
use core::sync::atomic::AtomicUsize;
use std::sync::Arc;

use rvisor_kernel_core::Host;
use rvisor_kernel_platform::{BackingRegistry, GuestRam, LinuxHost};

use crate::mem::GuestAddress;

const RAM_BASE: u64 = 0x1000_0000;
const RAM_SIZE: usize = 64 * 1024;

struct NoopIrq {
    used: AtomicUsize,
    config: AtomicUsize,
}

impl NoopIrq {
    fn new() -> Self {
        Self {
            used: AtomicUsize::new(0),
            config: AtomicUsize::new(0),
        }
    }
}

impl Interrupt for NoopIrq {
    fn signal_used_queue(&self) {
        self.used.fetch_add(1, Ordering::Relaxed);
    }

    fn signal_config_change(&self) {
        self.config.fetch_add(1, Ordering::Relaxed);
    }
}

struct FuzzDevice {
    max_sizes: Vec<u16>,
    config: [u8; 32],
    popped_chains: usize,
}

impl FuzzDevice {
    fn new(max_sizes: Vec<u16>) -> Self {
        Self {
            max_sizes,
            config: [0; 32],
            popped_chains: 0,
        }
    }
}

impl VirtioDevice for FuzzDevice {
    fn device_type(&self) -> u32 {
        0x2a
    }

    fn features(&self) -> u64 {
        // Include unsupported transport bits to verify the transport strips them.
        0x5 | VIRTIO_RING_F_INDIRECT_DESC | VIRTIO_RING_F_EVENT_IDX
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.max_sizes
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        for (i, dst) in data.iter_mut().enumerate() {
            let idx = offset
                .checked_add(i as u64)
                .and_then(|v| usize::try_from(v).ok());
            *dst = idx
                .and_then(|pos| self.config.get(pos).copied())
                .unwrap_or(0);
        }
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        for (i, &src) in data.iter().enumerate() {
            if let Some(slot) = offset
                .checked_add(i as u64)
                .and_then(|v| usize::try_from(v).ok())
                .and_then(|pos| self.config.get_mut(pos))
            {
                *slot = src;
            }
        }
    }

    fn activate(&mut self, _features: u64) -> Result<(), Error> {
        Ok(())
    }

    fn queue_notify(
        &mut self,
        queue: usize,
        queues: &mut [Queue],
        mem: &GuestMemory,
        irq: &dyn Interrupt,
    ) -> Result<bool, Error> {
        let Some(q) = queues.get_mut(queue) else {
            return Ok(false);
        };
        let q_size = usize::from(q.size());
        let mut pushed = false;
        while let Some(chain) = q.pop(mem, 4096, 4096)? {
            assert!(
                chain.readable.capacity() <= q_size,
                "readable vec capacity {} exceeded queue size {q_size}",
                chain.readable.capacity()
            );
            assert!(
                chain.writable.capacity() <= q_size,
                "writable vec capacity {} exceeded queue size {q_size}",
                chain.writable.capacity()
            );
            assert!(chain.readable.len() + chain.writable.len() <= q_size);
            self.popped_chains += 1;
            q.push_used(mem, chain.head, 0)?;
            pushed = true;
        }
        if pushed && q.needs_notification(mem)? {
            irq.signal_used_queue();
        }
        Ok(false)
    }

    fn reset(&mut self) {
        self.config.fill(0);
    }
}

struct Lcg(u64);

impl Lcg {
    fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0
    }

    fn next_u32(&mut self) -> u32 {
        (self.next_u64() >> 32) as u32
    }
}

fn make_mem() -> GuestMemory {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(RAM_SIZE).expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
    host.release_region(region.id).expect("release_region");
    GuestMemory::new([(GuestAddress(RAM_BASE), Arc::new(ram))]).expect("GuestMemory::new")
}

fn write_u32(
    transport: &mut MmioTransport,
    offset: u64,
    val: u32,
    mem: &GuestMemory,
    irq: &dyn Interrupt,
) {
    transport.write(offset, &val.to_le_bytes(), mem, irq);
}

fn read_u32(transport: &mut MmioTransport, offset: u64) -> u32 {
    let mut buf = [0u8; 4];
    transport.read(offset, &mut buf);
    u32::from_le_bytes(buf)
}

#[test]
fn transport_strips_unsupported_features_and_adds_version_1() {
    let mem = make_mem();
    let irq = NoopIrq::new();
    let mut t = MmioTransport::new(Box::new(FuzzDevice::new(vec![16]))).expect("new");

    write_u32(&mut t, REG_DEVICE_FEATURES_SEL, 0, &mem, &irq);
    let low = read_u32(&mut t, REG_DEVICE_FEATURES);
    assert_eq!(low, 0x5);

    write_u32(&mut t, REG_DEVICE_FEATURES_SEL, 1, &mem, &irq);
    let high = read_u32(&mut t, REG_DEVICE_FEATURES);
    assert_eq!(high, 1);

    write_u32(&mut t, REG_DEVICE_FEATURES_SEL, 2, &mem, &irq);
    assert_eq!(read_u32(&mut t, REG_DEVICE_FEATURES), 0);
}

#[test]
fn host_event_runs_only_when_active_and_faults_like_queue_notify() {
    struct HostEventDevice {
        max_sizes: [u16; 1],
        calls: usize,
        fail_next: Option<Error>,
    }

    impl VirtioDevice for HostEventDevice {
        fn device_type(&self) -> u32 {
            0x2b
        }

        fn features(&self) -> u64 {
            0
        }

        fn queue_max_sizes(&self) -> &[u16] {
            &self.max_sizes
        }

        fn read_config(&self, _offset: u64, data: &mut [u8]) {
            data.fill(0);
        }

        fn write_config(&mut self, _offset: u64, _data: &[u8]) {}

        fn activate(&mut self, _features: u64) -> Result<(), Error> {
            Ok(())
        }

        fn queue_notify(
            &mut self,
            _queue: usize,
            _queues: &mut [Queue],
            _mem: &GuestMemory,
            _irq: &dyn Interrupt,
        ) -> Result<bool, Error> {
            Ok(false)
        }

        fn host_event(
            &mut self,
            _queues: &mut [Queue],
            _mem: &GuestMemory,
            irq: &dyn Interrupt,
        ) -> Result<bool, Error> {
            self.calls += 1;
            if let Some(err) = self.fail_next {
                return Err(err);
            }
            irq.signal_used_queue();
            Ok(false)
        }

        fn reset(&mut self) {
            self.fail_next = None;
        }
    }

    let mem = make_mem();
    let irq = NoopIrq::new();
    let dev = HostEventDevice {
        max_sizes: [16],
        calls: 0,
        fail_next: None,
    };
    let mut t = MmioTransport::new(Box::new(dev)).expect("new");

    // Inactive: host_event is a no-op.
    t.host_event(&mem, &irq);
    assert_eq!(irq.used.load(Ordering::Relaxed), 0);
    assert_eq!(t.interrupt_status(), 0);

    // Activate device.
    write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE, &mem, &irq);
    write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER,
        &mem,
        &irq,
    );
    write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 1, &mem, &irq);
    write_u32(&mut t, REG_DRIVER_FEATURES, 1, &mem, &irq);
    write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        &mem,
        &irq,
    );
    write_u32(&mut t, REG_QUEUE_SEL, 0, &mem, &irq);
    write_u32(&mut t, REG_QUEUE_NUM, 16, &mem, &irq);
    let desc = RAM_BASE + 0x1000;
    let avail = RAM_BASE + 0x2000;
    let used = RAM_BASE + 0x3000;
    write_u32(&mut t, REG_QUEUE_DESC_LOW, desc as u32, &mem, &irq);
    write_u32(&mut t, REG_QUEUE_DESC_HIGH, (desc >> 32) as u32, &mem, &irq);
    write_u32(&mut t, REG_QUEUE_DRIVER_LOW, avail as u32, &mem, &irq);
    write_u32(
        &mut t,
        REG_QUEUE_DRIVER_HIGH,
        (avail >> 32) as u32,
        &mem,
        &irq,
    );
    write_u32(&mut t, REG_QUEUE_DEVICE_LOW, used as u32, &mem, &irq);
    write_u32(
        &mut t,
        REG_QUEUE_DEVICE_HIGH,
        (used >> 32) as u32,
        &mem,
        &irq,
    );
    write_u32(&mut t, REG_QUEUE_READY, 1, &mem, &irq);
    write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        &mem,
        &irq,
    );

    // Active: host_event delivers and updates InterruptStatus.
    t.host_event(&mem, &irq);
    assert_eq!(irq.used.load(Ordering::Relaxed), 1);
    assert_eq!(t.interrupt_status(), INTERRUPT_VRING);

    // Fault during host_event sets DEVICE_NEEDS_RESET, deactivates, and raises config IRQ.
    let failing = |err: Error| {
        let mut t = MmioTransport::new(Box::new(HostEventDevice {
            max_sizes: [16],
            calls: 0,
            fail_next: Some(err),
        }))
        .expect("new");
        write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE, &mem, &irq);
        write_u32(
            &mut t,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER,
            &mem,
            &irq,
        );
        write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 1, &mem, &irq);
        write_u32(&mut t, REG_DRIVER_FEATURES, 1, &mem, &irq);
        write_u32(
            &mut t,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
            &mem,
            &irq,
        );
        write_u32(&mut t, REG_QUEUE_SEL, 0, &mem, &irq);
        write_u32(&mut t, REG_QUEUE_NUM, 16, &mem, &irq);
        write_u32(&mut t, REG_QUEUE_DESC_LOW, desc as u32, &mem, &irq);
        write_u32(&mut t, REG_QUEUE_DESC_HIGH, (desc >> 32) as u32, &mem, &irq);
        write_u32(&mut t, REG_QUEUE_DRIVER_LOW, avail as u32, &mem, &irq);
        write_u32(
            &mut t,
            REG_QUEUE_DRIVER_HIGH,
            (avail >> 32) as u32,
            &mem,
            &irq,
        );
        write_u32(&mut t, REG_QUEUE_DEVICE_LOW, used as u32, &mem, &irq);
        write_u32(
            &mut t,
            REG_QUEUE_DEVICE_HIGH,
            (used >> 32) as u32,
            &mem,
            &irq,
        );
        write_u32(&mut t, REG_QUEUE_READY, 1, &mem, &irq);
        write_u32(
            &mut t,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
            &mem,
            &irq,
        );
        t
    };
    let mut t2 = failing(Error::Device("host_event fault"));

    let before_cfg = irq.config.load(Ordering::Relaxed);
    t2.host_event(&mem, &irq);
    assert!(!t2.is_active());
    assert_ne!(t2.status() & STATUS_DEVICE_NEEDS_RESET, 0);
    assert_ne!(t2.interrupt_status() & INTERRUPT_CONFIG, 0);
    assert_eq!(irq.config.load(Ordering::Relaxed), before_cfg + 1);

    // Subsequent host_event while halted is ignored.
    assert!(!t2.host_event(&mem, &irq));
    assert_eq!(irq.config.load(Ordering::Relaxed), before_cfg + 1);

    // An error the guest can cause is not the host's; a platform error is, and is taken once.
    assert_eq!(t2.take_host_error(), None);
    let mut t3 = failing(Error::Platform(PlatformError::Backend(14)));
    t3.host_event(&mem, &irq);
    assert_ne!(t3.status() & STATUS_DEVICE_NEEDS_RESET, 0);
    assert_eq!(t3.take_host_error(), Some(PlatformError::Backend(14)));
    assert_eq!(t3.take_host_error(), None);
}

#[test]
fn notify_queue_enforces_rules_and_propagates_more_work() {
    struct BudgetDevice {
        max_sizes: [u16; 2],
        more: bool,
        fail: bool,
        notified: Vec<usize>,
    }

    impl VirtioDevice for BudgetDevice {
        fn device_type(&self) -> u32 {
            0x2c
        }

        fn features(&self) -> u64 {
            0
        }

        fn queue_max_sizes(&self) -> &[u16] {
            &self.max_sizes
        }

        fn read_config(&self, _offset: u64, data: &mut [u8]) {
            data.fill(0);
        }

        fn write_config(&mut self, _offset: u64, _data: &[u8]) {}

        fn activate(&mut self, _features: u64) -> Result<(), Error> {
            Ok(())
        }

        fn queue_notify(
            &mut self,
            queue: usize,
            _queues: &mut [Queue],
            _mem: &GuestMemory,
            irq: &dyn Interrupt,
        ) -> Result<bool, Error> {
            self.notified.push(queue);
            if self.fail {
                return Err(Error::Device("notify fault"));
            }
            irq.signal_used_queue();
            Ok(self.more)
        }

        fn reset(&mut self) {
            self.fail = false;
        }
    }

    let mem = make_mem();
    let irq = NoopIrq::new();
    let mut t = MmioTransport::new(Box::new(BudgetDevice {
        max_sizes: [16, 16],
        more: true,
        fail: false,
        notified: Vec::new(),
    }))
    .expect("new");

    // Inactive: notify_queue is a no-op returning false.
    assert!(!t.notify_queue(0, &mem, &irq));
    assert_eq!(irq.used.load(Ordering::Relaxed), 0);

    // Bring up with only queue 0 ready (queue 1 left unready).
    write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE, &mem, &irq);
    write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER,
        &mem,
        &irq,
    );
    write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 1, &mem, &irq);
    write_u32(&mut t, REG_DRIVER_FEATURES, 1, &mem, &irq);
    write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        &mem,
        &irq,
    );
    let desc = RAM_BASE + 0x1000;
    let avail = RAM_BASE + 0x2000;
    let used = RAM_BASE + 0x3000;
    write_u32(&mut t, REG_QUEUE_SEL, 0, &mem, &irq);
    write_u32(&mut t, REG_QUEUE_NUM, 16, &mem, &irq);
    write_u32(&mut t, REG_QUEUE_DESC_LOW, desc as u32, &mem, &irq);
    write_u32(&mut t, REG_QUEUE_DESC_HIGH, (desc >> 32) as u32, &mem, &irq);
    write_u32(&mut t, REG_QUEUE_DRIVER_LOW, avail as u32, &mem, &irq);
    write_u32(
        &mut t,
        REG_QUEUE_DRIVER_HIGH,
        (avail >> 32) as u32,
        &mem,
        &irq,
    );
    write_u32(&mut t, REG_QUEUE_DEVICE_LOW, used as u32, &mem, &irq);
    write_u32(
        &mut t,
        REG_QUEUE_DEVICE_HIGH,
        (used >> 32) as u32,
        &mem,
        &irq,
    );
    write_u32(&mut t, REG_QUEUE_READY, 1, &mem, &irq);
    write_u32(
        &mut t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        &mem,
        &irq,
    );

    // Unready queue 1 and out-of-range queue 2 return false without calling device.
    assert!(!t.notify_queue(1, &mem, &irq));
    assert!(!t.notify_queue(2, &mem, &irq));
    assert_eq!(irq.used.load(Ordering::Relaxed), 0);

    // Ready queue 0 runs and returns more = true.
    assert!(t.notify_queue(0, &mem, &irq));
    assert_eq!(irq.used.load(Ordering::Relaxed), 1);

    // Faulting device returns false, sets DEVICE_NEEDS_RESET, deactivates, and raises config IRQ.
    let mut t_fail = MmioTransport::new(Box::new(BudgetDevice {
        max_sizes: [16, 16],
        more: true,
        fail: true,
        notified: Vec::new(),
    }))
    .expect("new");
    write_u32(&mut t_fail, REG_STATUS, STATUS_ACKNOWLEDGE, &mem, &irq);
    write_u32(
        &mut t_fail,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER,
        &mem,
        &irq,
    );
    write_u32(&mut t_fail, REG_DRIVER_FEATURES_SEL, 1, &mem, &irq);
    write_u32(&mut t_fail, REG_DRIVER_FEATURES, 1, &mem, &irq);
    write_u32(
        &mut t_fail,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        &mem,
        &irq,
    );
    write_u32(&mut t_fail, REG_QUEUE_SEL, 0, &mem, &irq);
    write_u32(&mut t_fail, REG_QUEUE_NUM, 16, &mem, &irq);
    write_u32(&mut t_fail, REG_QUEUE_DESC_LOW, desc as u32, &mem, &irq);
    write_u32(
        &mut t_fail,
        REG_QUEUE_DESC_HIGH,
        (desc >> 32) as u32,
        &mem,
        &irq,
    );
    write_u32(&mut t_fail, REG_QUEUE_DRIVER_LOW, avail as u32, &mem, &irq);
    write_u32(
        &mut t_fail,
        REG_QUEUE_DRIVER_HIGH,
        (avail >> 32) as u32,
        &mem,
        &irq,
    );
    write_u32(&mut t_fail, REG_QUEUE_DEVICE_LOW, used as u32, &mem, &irq);
    write_u32(
        &mut t_fail,
        REG_QUEUE_DEVICE_HIGH,
        (used >> 32) as u32,
        &mem,
        &irq,
    );
    write_u32(&mut t_fail, REG_QUEUE_READY, 1, &mem, &irq);
    write_u32(
        &mut t_fail,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        &mem,
        &irq,
    );
    let cfg_before = irq.config.load(Ordering::Relaxed);
    assert!(!t_fail.notify_queue(0, &mem, &irq));
    assert!(!t_fail.is_active());
    assert_ne!(t_fail.status() & STATUS_DEVICE_NEEDS_RESET, 0);
    assert_eq!(irq.config.load(Ordering::Relaxed), cfg_before + 1);
}

#[test]
fn random_register_writes_and_queue_contents_never_panic_or_exceed_bounds() {
    let mem = make_mem();
    let irq = NoopIrq::new();
    let mut t = MmioTransport::new(Box::new(FuzzDevice::new(vec![16, 32]))).expect("new");
    let mut rng = Lcg(0x5eed_cafe_1234_5678);

    let reg_offsets: [u64; 22] = [
        REG_MAGIC_VALUE,
        REG_VERSION,
        REG_DEVICE_ID,
        REG_VENDOR_ID,
        REG_DEVICE_FEATURES,
        REG_DEVICE_FEATURES_SEL,
        REG_DRIVER_FEATURES,
        REG_DRIVER_FEATURES_SEL,
        REG_QUEUE_SEL,
        REG_QUEUE_NUM_MAX,
        REG_QUEUE_NUM,
        REG_QUEUE_READY,
        REG_QUEUE_NOTIFY,
        REG_INTERRUPT_STATUS,
        REG_INTERRUPT_ACK,
        REG_STATUS,
        REG_QUEUE_DESC_LOW,
        REG_QUEUE_DESC_HIGH,
        REG_QUEUE_DRIVER_LOW,
        REG_QUEUE_DRIVER_HIGH,
        REG_QUEUE_DEVICE_LOW,
        REG_QUEUE_DEVICE_HIGH,
    ];

    const DESC_BASE: u64 = RAM_BASE + 0x1000;
    const AVAIL_BASE: u64 = RAM_BASE + 0x2000;
    const USED_BASE: u64 = RAM_BASE + 0x3000;
    const BUF_BASE: u64 = RAM_BASE + 0x4000;

    for step in 0..200_000u32 {
        // Periodically drive a valid bring-up so the random mutations also hit live queues.
        if step.is_multiple_of(1000) {
            write_u32(&mut t, REG_STATUS, 0, &mem, &irq);
            write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE, &mem, &irq);
            write_u32(
                &mut t,
                REG_STATUS,
                STATUS_ACKNOWLEDGE | STATUS_DRIVER,
                &mem,
                &irq,
            );
            write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 0, &mem, &irq);
            write_u32(&mut t, REG_DRIVER_FEATURES, 0x1, &mem, &irq);
            write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 1, &mem, &irq);
            write_u32(&mut t, REG_DRIVER_FEATURES, 1, &mem, &irq);
            write_u32(
                &mut t,
                REG_STATUS,
                STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
                &mem,
                &irq,
            );
            write_u32(&mut t, REG_QUEUE_SEL, 0, &mem, &irq);
            write_u32(&mut t, REG_QUEUE_NUM, 16, &mem, &irq);
            write_u32(&mut t, REG_QUEUE_DESC_LOW, DESC_BASE as u32, &mem, &irq);
            write_u32(
                &mut t,
                REG_QUEUE_DESC_HIGH,
                (DESC_BASE >> 32) as u32,
                &mem,
                &irq,
            );
            write_u32(&mut t, REG_QUEUE_DRIVER_LOW, AVAIL_BASE as u32, &mem, &irq);
            write_u32(
                &mut t,
                REG_QUEUE_DRIVER_HIGH,
                (AVAIL_BASE >> 32) as u32,
                &mem,
                &irq,
            );
            write_u32(&mut t, REG_QUEUE_DEVICE_LOW, USED_BASE as u32, &mem, &irq);
            write_u32(
                &mut t,
                REG_QUEUE_DEVICE_HIGH,
                (USED_BASE >> 32) as u32,
                &mem,
                &irq,
            );
            write_u32(&mut t, REG_QUEUE_READY, 1, &mem, &irq);
            write_u32(
                &mut t,
                REG_STATUS,
                STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
                &mem,
                &irq,
            );
            // Reset avail.idx in guest RAM to 0 after device reset.
            mem.store_u16(GuestAddress(AVAIL_BASE + 2), 0, Ordering::Release)
                .expect("reset avail.idx");
        }

        let mode = rng.next_u32() % 10;
        match mode {
            0..=3 => {
                // Mutate queue descriptors and avail ring with a mix of valid and wild values.
                let desc_idx = u64::from(rng.next_u32() % 16);
                let addr = if (rng.next_u32() & 1) == 0 {
                    BUF_BASE + u64::from(rng.next_u32() % 4096)
                } else {
                    rng.next_u64()
                };
                let len = if (rng.next_u32() & 1) == 0 {
                    1 + (rng.next_u32() % 256)
                } else {
                    rng.next_u32()
                };
                let flags = (rng.next_u32() & 0x7) as u16;
                let next = (rng.next_u32() % 20) as u16;
                let mut raw = [0u8; 16];
                raw[0..8].copy_from_slice(&addr.to_le_bytes());
                raw[8..12].copy_from_slice(&len.to_le_bytes());
                raw[12..14].copy_from_slice(&flags.to_le_bytes());
                raw[14..16].copy_from_slice(&next.to_le_bytes());
                mem.write(GuestAddress(DESC_BASE + desc_idx * 16), &raw)
                    .expect("write desc");

                let slot = u64::from(rng.next_u32() % 16);
                mem.store_u16(
                    GuestAddress(AVAIL_BASE + 4 + slot * 2),
                    (rng.next_u32() % 20) as u16,
                    Ordering::Relaxed,
                )
                .expect("write avail ring");
                let cur = mem
                    .load_u16(GuestAddress(AVAIL_BASE + 2), Ordering::Relaxed)
                    .expect("load avail idx");
                let delta = if rng.next_u32().is_multiple_of(8) {
                    (rng.next_u32() & 0xffff) as u16
                } else {
                    1
                };
                mem.store_u16(
                    GuestAddress(AVAIL_BASE + 2),
                    cur.wrapping_add(delta),
                    Ordering::Release,
                )
                .expect("store avail idx");
                write_u32(&mut t, REG_QUEUE_NOTIFY, rng.next_u32() % 3, &mem, &irq);
            }
            4..=6 => {
                // Structured register write with random value and width.
                let off = reg_offsets[(rng.next_u32() as usize) % reg_offsets.len()];
                let val = rng.next_u64().to_le_bytes();
                let width = if rng.next_u32().is_multiple_of(4) {
                    (rng.next_u32() as usize) % 9
                } else {
                    4
                };
                t.write(off, &val[..width], &mem, &irq);
            }
            7..=8 => {
                // Completely arbitrary offset (including unassigned and config space).
                let off = u64::from(rng.next_u32() % 0x140);
                let width = (rng.next_u32() as usize) % 9;
                let val = rng.next_u64().to_le_bytes();
                t.write(off, &val[..width], &mem, &irq);
            }
            _ => {
                // Arbitrary read across control registers, unassigned holes, and config space.
                let off = u64::from(rng.next_u32() % 0x140);
                let width = (rng.next_u32() as usize) % 9;
                let mut buf = [0xaau8; 8];
                t.read(off, &mut buf[..width]);
            }
        }
    }
}

fn drive_to_driver_ok(t: &mut MmioTransport, mem: &GuestMemory, irq: &dyn Interrupt) {
    const NEGOTIATING: u32 = STATUS_ACKNOWLEDGE | STATUS_DRIVER;
    write_u32(t, REG_STATUS, STATUS_ACKNOWLEDGE, mem, irq);
    write_u32(t, REG_STATUS, NEGOTIATING, mem, irq);
    write_u32(t, REG_DRIVER_FEATURES_SEL, 1, mem, irq);
    write_u32(t, REG_DRIVER_FEATURES, 1, mem, irq);
    write_u32(t, REG_STATUS, NEGOTIATING | STATUS_FEATURES_OK, mem, irq);
    write_u32(t, REG_QUEUE_SEL, 0, mem, irq);
    write_u32(t, REG_QUEUE_NUM, 16, mem, irq);
    let ring = |page: u64| (RAM_BASE + page * 0x1000) as u32;
    write_u32(t, REG_QUEUE_DESC_LOW, ring(1), mem, irq);
    write_u32(t, REG_QUEUE_DRIVER_LOW, ring(2), mem, irq);
    write_u32(t, REG_QUEUE_DEVICE_LOW, ring(3), mem, irq);
    write_u32(t, REG_QUEUE_READY, 1, mem, irq);
    write_u32(
        t,
        REG_STATUS,
        NEGOTIATING | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        mem,
        irq,
    );
    assert!(t.is_active());
}

#[test]
fn snapshot_of_a_halted_device_ignores_the_chain_it_holds() {
    struct HoldingDevice {
        max_sizes: [u16; 1],
        holding: bool,
    }

    impl VirtioDevice for HoldingDevice {
        fn device_type(&self) -> u32 {
            0x2c
        }

        fn features(&self) -> u64 {
            0
        }

        fn queue_max_sizes(&self) -> &[u16] {
            &self.max_sizes
        }

        fn read_config(&self, _offset: u64, data: &mut [u8]) {
            data.fill(0);
        }

        fn write_config(&mut self, _offset: u64, _data: &[u8]) {}

        fn activate(&mut self, _features: u64) -> Result<(), Error> {
            Ok(())
        }

        fn queue_notify(
            &mut self,
            _queue: usize,
            _queues: &mut [Queue],
            _mem: &GuestMemory,
            _irq: &dyn Interrupt,
        ) -> Result<bool, Error> {
            self.holding = true;
            Ok(false)
        }

        fn has_in_flight(&self) -> bool {
            self.holding
        }

        fn reset(&mut self) {
            self.holding = false;
        }
    }

    let new_transport = || {
        MmioTransport::new(Box::new(HoldingDevice {
            max_sizes: [16],
            holding: false,
        }))
        .expect("new")
    };
    let mem = make_mem();
    let irq = NoopIrq::new();
    let mut t = new_transport();
    drive_to_driver_ok(&mut t, &mem, &irq);
    write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);

    assert_eq!(
        t.snapshot(),
        Err(Error::SnapshotMalformed(
            "virtio device has in-flight chain"
        ))
    );

    write_u32(&mut t, REG_STATUS, STATUS_FAILED, &mem, &irq);
    let state = t.snapshot().expect("a halted device saves");
    assert_ne!(state.status & STATUS_FAILED, 0);

    let mut restored = new_transport();
    restored.restore(&state, &mem).expect("restore");
    assert!(!restored.is_active());
    assert_eq!(restored.status(), state.status);
    assert!(!restored.device().has_in_flight());
}

#[test]
fn restore_refuses_transport_states_no_driver_can_reach() {
    const NEGOTIATED: u32 = STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK;
    type Change = fn(&mut MmioTransportState);

    fn unready(state: &mut MmioTransportState) {
        for q in &mut state.queues {
            q.configured_size = 0;
            q.ready = false;
            q.faulted = false;
            q.desc_table = GuestAddress(0);
            q.avail_ring = GuestAddress(0);
            q.used_ring = GuestAddress(0);
            q.next_avail = 0;
            q.next_used = 0;
        }
    }

    let new_transport = || MmioTransport::new(Box::new(FuzzDevice::new(vec![16]))).expect("new");
    let mem = make_mem();
    let irq = NoopIrq::new();
    let mut t = new_transport();
    drive_to_driver_ok(&mut t, &mem, &irq);
    let base = t.snapshot().expect("snapshot");

    let reachable: [(&str, Change); 4] = [
        ("active", |_| {}),
        ("failed while active", |s| s.status |= STATUS_FAILED),
        ("needs reset", |s| s.status |= STATUS_DEVICE_NEEDS_RESET),
        ("failed before DRIVER", |s| {
            unready(s);
            s.driver_features = 0;
            s.driver_features_sel = 0;
            s.status = STATUS_ACKNOWLEDGE | STATUS_FAILED;
        }),
    ];
    for (name, change) in reachable {
        let mut state = base.clone();
        change(&mut state);
        assert_eq!(new_transport().restore(&state, &mem), Ok(()), "{name}");
    }

    let unreachable: [(&str, Change); 13] = [
        ("ready queue before FEATURES_OK", |s| {
            s.status = STATUS_ACKNOWLEDGE | STATUS_DRIVER;
        }),
        ("failed with status bits out of order", |s| {
            s.status = STATUS_FAILED | STATUS_DRIVER_OK;
        }),
        ("needs reset without DRIVER_OK", |s| {
            s.status = NEGOTIATED | STATUS_DEVICE_NEEDS_RESET;
        }),
        ("failed and needs reset together", |s| {
            s.status |= STATUS_FAILED | STATUS_DEVICE_NEEDS_RESET;
        }),
        ("failed with a feature never offered", |s| {
            s.status |= STATUS_FAILED;
            s.driver_features |= 1 << 40;
        }),
        ("interrupt pending on a reset device", |s| {
            unready(s);
            s.driver_features = 0;
            s.driver_features_sel = 0;
            s.status = 0;
            s.interrupt_status = INTERRUPT_VRING;
        }),
        ("ring indices moved before DRIVER_OK", |s| {
            s.status = NEGOTIATED;
            for q in &mut s.queues {
                q.next_avail = 5;
                q.next_used = 5;
            }
        }),
        ("features written before DRIVER", |s| {
            unready(s);
            s.driver_features_sel = 0;
            s.status = STATUS_ACKNOWLEDGE;
        }),
        ("feature selector written before DRIVER", |s| {
            unready(s);
            s.driver_features = 0;
            s.status = 0;
        }),
        ("unready queue size before FEATURES_OK", |s| {
            unready(s);
            s.status = STATUS_ACKNOWLEDGE | STATUS_DRIVER;
            s.queues[0].configured_size = 16;
        }),
        ("unready queue desc_table before FEATURES_OK", |s| {
            unready(s);
            s.status = STATUS_ACKNOWLEDGE | STATUS_DRIVER;
            s.queues[0].desc_table = GuestAddress(RAM_BASE + 0x1000);
        }),
        ("unready queue avail_ring before FEATURES_OK", |s| {
            unready(s);
            s.status = STATUS_ACKNOWLEDGE | STATUS_DRIVER;
            s.queues[0].avail_ring = GuestAddress(RAM_BASE + 0x2000);
        }),
        ("unready queue used_ring before FEATURES_OK", |s| {
            unready(s);
            s.status = STATUS_ACKNOWLEDGE | STATUS_DRIVER;
            s.queues[0].used_ring = GuestAddress(RAM_BASE + 0x3000);
        }),
    ];
    for (name, change) in unreachable {
        let mut state = base.clone();
        change(&mut state);
        assert!(
            matches!(
                new_transport().restore(&state, &mem),
                Err(Error::SnapshotMalformed(_))
            ),
            "{name}"
        );
    }
}
