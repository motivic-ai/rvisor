use core::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rvisor_kernel_core::Host as _;
use rvisor_kernel_platform::{BackingRegistry, GuestRam, LinuxHost};
use rvisor_vivid::mmio::{
    REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL, REG_QUEUE_DESC_HIGH, REG_QUEUE_DESC_LOW,
    REG_QUEUE_DEVICE_HIGH, REG_QUEUE_DEVICE_LOW, REG_QUEUE_DRIVER_HIGH, REG_QUEUE_DRIVER_LOW,
    REG_QUEUE_NUM, REG_QUEUE_READY, REG_QUEUE_SEL, REG_STATUS, STATUS_ACKNOWLEDGE, STATUS_DRIVER,
    STATUS_DRIVER_OK, STATUS_FEATURES_OK,
};
use rvisor_vivid::queue::{VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE};
use rvisor_vivid::{
    Error, GuestAddress, GuestMemory, Interrupt, MmioTransport, Queue, VirtioDevice,
};
use tempfile::TempDir;

pub(crate) const RAM_BASE: u64 = 0x1000_0000;
pub(crate) const RAM_SIZE: usize = 256 * 1024;
pub(crate) const ECHO_DEVICE_TYPE: u32 = 0x20;
pub(crate) const ECHO_FEAT_LOW: u64 = 1 << 5;
pub(crate) const ECHO_FEAT_HIGH: u64 = 1 << 50;
pub(crate) const ECHO_OP_COPY: u32 = 1;

pub(crate) struct TestIrq {
    used: AtomicUsize,
    config: AtomicUsize,
}

impl TestIrq {
    pub(crate) fn new() -> Self {
        Self {
            used: AtomicUsize::new(0),
            config: AtomicUsize::new(0),
        }
    }

    pub(crate) fn used_count(&self) -> usize {
        self.used.load(Ordering::Acquire)
    }

    pub(crate) fn config_count(&self) -> usize {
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
pub(crate) struct EchoStats {
    pub(crate) activated_features: Option<u64>,
    pub(crate) activate_count: usize,
    pub(crate) reset_count: usize,
    pub(crate) notify_count: usize,
    pub(crate) completed_requests: usize,
    pub(crate) rejected_headers: usize,
    pub(crate) total_bytes_copied: u64,
    pub(crate) fail_activate: bool,
    pub(crate) config: [u8; 32],
}

pub(crate) struct EchoDevice {
    features: u64,
    queue_max_sizes: Vec<u16>,
    max_readable: u64,
    max_writable: u64,
    stats: Arc<Mutex<EchoStats>>,
}

impl EchoDevice {
    pub(crate) fn new(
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

pub(crate) fn alloc_guest_ram(bytes: usize) -> Arc<GuestRam> {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(bytes).expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
    host.release_region(region.id).expect("release_region");
    Arc::new(ram)
}

pub(crate) fn make_guest_memory(bytes: usize) -> GuestMemory {
    let ram = alloc_guest_ram(bytes);
    GuestMemory::new([(GuestAddress(RAM_BASE), ram)]).expect("GuestMemory::new")
}

pub(crate) fn mmio_read_u32(t: &mut MmioTransport, offset: u64) -> u32 {
    let mut buf = [0u8; 4];
    t.read(offset, &mut buf);
    u32::from_le_bytes(buf)
}

pub(crate) fn mmio_write_u32(
    t: &mut MmioTransport,
    offset: u64,
    val: u32,
    mem: &GuestMemory,
    irq: &dyn Interrupt,
) {
    t.write(offset, &val.to_le_bytes(), mem, irq);
}

pub(crate) fn write_desc(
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

pub(crate) struct QueueLayout {
    pub(crate) size: u16,
    pub(crate) desc: u64,
    pub(crate) avail: u64,
    pub(crate) used: u64,
}

pub(crate) fn configure_queue(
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

pub(crate) fn bring_up_device(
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

pub(crate) fn temp_dir(tag: &str) -> TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-vivid-acc-{tag}-"))
        .tempdir()
        .expect("create temp dir")
}

pub(crate) struct DriverQueue {
    pub(crate) layout: QueueLayout,
    pub(crate) next_avail: u16,
    pub(crate) last_used: u16,
}

impl DriverQueue {
    pub(crate) fn new(layout: QueueLayout) -> Self {
        Self {
            layout,
            next_avail: 0,
            last_used: 0,
        }
    }

    pub(crate) fn reset(&mut self, mem: &GuestMemory) {
        let avail_len = 6 + usize::from(self.layout.size) * 2;
        let used_len = 6 + usize::from(self.layout.size) * 8;
        mem.write(GuestAddress(self.layout.avail), &vec![0u8; avail_len])
            .expect("zero avail");
        mem.write(GuestAddress(self.layout.used), &vec![0u8; used_len])
            .expect("zero used");
        self.next_avail = 0;
        self.last_used = 0;
    }

    pub(crate) fn submit_chain(&mut self, mem: &GuestMemory, head: u16, segs: &[(u64, u32, bool)]) {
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

    pub(crate) fn used_idx(&self, mem: &GuestMemory) -> u16 {
        mem.load_u16(GuestAddress(self.layout.used + 2), Ordering::Acquire)
            .expect("used idx")
    }

    pub(crate) fn pop_used(&mut self, mem: &GuestMemory) -> Option<(u16, u32)> {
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

pub(crate) fn encode_blk_hdr(req_type: u32, sector: u64) -> [u8; 16] {
    let mut hdr = [0u8; 16];
    hdr[0..4].copy_from_slice(&req_type.to_le_bytes());
    hdr[8..16].copy_from_slice(&sector.to_le_bytes());
    hdr
}
