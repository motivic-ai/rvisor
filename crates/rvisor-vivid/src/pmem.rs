//! Virtio pmem device: a range of guest physical memory the guest uses as a persistent-memory
//! disk (`/dev/pmemN`), which a filesystem mounted with `dax` maps into processes without a copy.

use crate::device::{Interrupt, VirtioDevice};
use crate::error::Error;
use crate::mem::{GuestAddress, GuestMemory};
use crate::queue::Queue;

/// Virtio device type for pmem.
pub const VIRTIO_ID_PMEM: u32 = 27;

/// The guest maps the range in units of this size, so its start and length are multiples of it.
pub const PMEM_ALIGN: u64 = 2 * 1024 * 1024;

const VIRTIO_PMEM_REQ_TYPE_FLUSH: u32 = 0;
pub(crate) const QUEUE_SIZE: u16 = 64;
/// Most requests one notification answers before the device thread looks at its other work.
pub const MAX_REQUESTS_PER_NOTIFY: usize = 16;
const REQ_BYTES: u32 = 4;
const RESP_BYTES: u32 = 4;

/// Virtio pmem device (device type 27, one request queue carrying flush requests).
///
/// The memory itself is not the device's: the machine maps it into the guest at `start`, and the
/// device tells the guest where it is.
pub struct Pmem {
    config: [u8; 16],
    queue_max_sizes: [u16; 1],
}

impl Pmem {
    /// A device for the `len` bytes of guest physical memory at `start`.
    pub fn new(start: GuestAddress, len: u64) -> Result<Self, Error> {
        if len == 0 || !len.is_multiple_of(PMEM_ALIGN) || !start.raw().is_multiple_of(PMEM_ALIGN) {
            return Err(Error::Device(
                "pmem range is not a non-zero multiple of 2 MiB at a 2 MiB boundary",
            ));
        }
        // `struct virtio_pmem_config` (linux/virtio_pmem.h): __le64 start, __le64 size.
        let mut config = [0u8; 16];
        config[0..8].copy_from_slice(&start.raw().to_le_bytes());
        config[8..16].copy_from_slice(&len.to_le_bytes());
        Ok(Self {
            config,
            queue_max_sizes: [QUEUE_SIZE],
        })
    }
}

impl VirtioDevice for Pmem {
    fn device_type(&self) -> u32 {
        VIRTIO_ID_PMEM
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.queue_max_sizes
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        for (i, dst) in data.iter_mut().enumerate() {
            let pos = offset
                .checked_add(i as u64)
                .and_then(|v| usize::try_from(v).ok());
            *dst = pos.and_then(|p| self.config.get(p).copied()).unwrap_or(0);
        }
    }

    fn write_config(&mut self, _offset: u64, _data: &[u8]) {}

    fn activate(&mut self, _features: u64) -> Result<(), Error> {
        Ok(())
    }

    /// Answers flush requests, at most [`MAX_REQUESTS_PER_NOTIFY`] a call. The memory is the
    /// machine's own copy, so there is nothing to write anywhere and a flush succeeds at once;
    /// any other request type is answered with a non-zero result.
    fn queue_notify(
        &mut self,
        queue: usize,
        queues: &mut [Queue],
        mem: &GuestMemory,
        irq: &dyn Interrupt,
    ) -> Result<bool, Error> {
        if queue != 0 {
            return Ok(false);
        }
        let Some(q) = queues.get_mut(0) else {
            return Ok(false);
        };
        if !q.is_ready() {
            return Ok(false);
        }
        let mut pushed = false;
        let mut requests = 0usize;
        while requests < MAX_REQUESTS_PER_NOTIFY {
            let Some(chain) = q.pop(mem, u64::from(REQ_BYTES), u64::from(RESP_BYTES))? else {
                break;
            };
            requests += 1;
            let (Some(req), Some(resp)) = (chain.readable.first(), chain.writable.first()) else {
                return Err(Error::Device(
                    "pmem request without a request or a response",
                ));
            };
            if req.len != REQ_BYTES || resp.len != RESP_BYTES {
                return Err(Error::Device("pmem request or response of the wrong size"));
            }
            let mut kind = [0u8; 4];
            mem.read(req.addr, &mut kind)?;
            let ret = u32::from(u32::from_le_bytes(kind) != VIRTIO_PMEM_REQ_TYPE_FLUSH);
            mem.write(resp.addr, &ret.to_le_bytes())?;
            q.push_used(mem, chain.head, RESP_BYTES)?;
            pushed = true;
        }
        if pushed && q.needs_notification(mem)? {
            irq.signal_used_queue();
        }
        Ok(requests == MAX_REQUESTS_PER_NOTIFY && q.has_available(mem)?)
    }

    fn reset(&mut self) {}
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use rvisor_kernel_core::Host;
    use rvisor_kernel_platform::{BackingRegistry, GuestRam, LinuxHost};

    use super::*;
    use crate::mmio::{
        MmioTransport, REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL, REG_QUEUE_DESC_LOW,
        REG_QUEUE_DEVICE_LOW, REG_QUEUE_DRIVER_LOW, REG_QUEUE_NUM, REG_QUEUE_READY, REG_QUEUE_SEL,
        REG_STATUS, STATUS_ACKNOWLEDGE, STATUS_DRIVER, STATUS_DRIVER_OK, STATUS_FEATURES_OK,
    };
    use crate::queue::{VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE};

    const RAM_BASE: u64 = 0x2000_0000;
    const DESC: u64 = RAM_BASE + 0x1000;
    const AVAIL: u64 = RAM_BASE + 0x2000;
    const USED: u64 = RAM_BASE + 0x3000;
    const REQS: u64 = RAM_BASE + 0x4000;
    const RESPS: u64 = RAM_BASE + 0x5000;
    const GIB: u64 = 1 << 30;

    struct CountIrq(AtomicUsize);

    impl Interrupt for CountIrq {
        fn signal_used_queue(&self) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
        fn signal_config_change(&self) {}
    }

    fn make_mem() -> GuestMemory {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(64 * 1024).expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
        host.release_region(region.id).expect("release_region");
        GuestMemory::new([(GuestAddress(RAM_BASE), Arc::new(ram))]).expect("GuestMemory::new")
    }

    fn bring_up(mem: &GuestMemory, irq: &CountIrq) -> MmioTransport {
        let pmem = Pmem::new(GuestAddress(5 * GIB), 4 * PMEM_ALIGN).expect("pmem");
        let mut t = MmioTransport::new(Box::new(pmem)).expect("transport");
        let mut reg = |off: u64, v: u32| t.write(off, &v.to_le_bytes(), mem, irq);
        reg(REG_STATUS, STATUS_ACKNOWLEDGE);
        reg(REG_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
        reg(REG_DRIVER_FEATURES_SEL, 1);
        reg(REG_DRIVER_FEATURES, 1);
        reg(
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        );
        reg(REG_QUEUE_SEL, 0);
        reg(REG_QUEUE_NUM, u32::from(QUEUE_SIZE));
        reg(REG_QUEUE_DESC_LOW, DESC as u32);
        reg(REG_QUEUE_DRIVER_LOW, AVAIL as u32);
        reg(REG_QUEUE_DEVICE_LOW, USED as u32);
        reg(REG_QUEUE_READY, 1);
        reg(
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        );
        t
    }

    /// Queues one request per entry of `kinds`, each a `req_len`-byte request and a 4-byte
    /// response preset to a value no reply uses.
    fn queue_requests(mem: &GuestMemory, kinds: &[u32], req_len: u32) {
        for (i, kind) in kinds.iter().enumerate() {
            let n = i as u64;
            let head = (i as u16) * 2;
            mem.write(GuestAddress(REQS + n * 8), &kind.to_le_bytes())
                .expect("request");
            mem.write(GuestAddress(RESPS + n * 8), &0xdead_beef_u32.to_le_bytes())
                .expect("response");
            for (idx, addr, len, flags, next) in [
                (head, REQS + n * 8, req_len, VIRTQ_DESC_F_NEXT, head + 1),
                (head + 1, RESPS + n * 8, 4, VIRTQ_DESC_F_WRITE, 0),
            ] {
                let mut raw = [0u8; 16];
                raw[0..8].copy_from_slice(&addr.to_le_bytes());
                raw[8..12].copy_from_slice(&len.to_le_bytes());
                raw[12..14].copy_from_slice(&flags.to_le_bytes());
                raw[14..16].copy_from_slice(&next.to_le_bytes());
                mem.write(GuestAddress(DESC + u64::from(idx) * 16), &raw)
                    .expect("descriptor");
            }
            mem.store_u16(GuestAddress(AVAIL + 4 + n * 2), head, Ordering::Relaxed)
                .expect("avail ring");
        }
        mem.store_u16(
            GuestAddress(AVAIL + 2),
            kinds.len() as u16,
            Ordering::Release,
        )
        .expect("avail idx");
    }

    fn used_idx(mem: &GuestMemory) -> u16 {
        mem.load_u16(GuestAddress(USED + 2), Ordering::Acquire)
            .expect("used idx")
    }

    fn response(mem: &GuestMemory, i: u64) -> u32 {
        mem.load_u32(GuestAddress(RESPS + i * 8), Ordering::Acquire)
            .expect("response")
    }

    #[test]
    fn pmem_new_checks_the_range_and_exposes_it_in_config() {
        for (start, len) in [
            (5 * GIB, 0),
            (5 * GIB, PMEM_ALIGN - 4096),
            (5 * GIB, PMEM_ALIGN + 4096),
            (5 * GIB + 4096, PMEM_ALIGN),
        ] {
            assert!(
                Pmem::new(GuestAddress(start), len).is_err(),
                "start {start:#x} len {len:#x}"
            );
        }

        let mut pmem = Pmem::new(GuestAddress(5 * GIB), 3 * PMEM_ALIGN).expect("pmem");
        assert_eq!(pmem.device_type(), 27);
        assert_eq!(pmem.features(), 0);
        assert_eq!(pmem.queue_max_sizes(), &[QUEUE_SIZE]);

        let mut config = [0xffu8; 24];
        pmem.read_config(0, &mut config);
        assert_eq!(
            u64::from_le_bytes(config[0..8].try_into().expect("start")),
            5 * GIB
        );
        assert_eq!(
            u64::from_le_bytes(config[8..16].try_into().expect("size")),
            3 * PMEM_ALIGN
        );
        assert_eq!(config[16..], [0u8; 8]);

        pmem.write_config(8, &[0xaa; 8]);
        let mut size = [0u8; 8];
        pmem.read_config(8, &mut size);
        assert_eq!(u64::from_le_bytes(size), 3 * PMEM_ALIGN);

        let mut far = [0xeeu8; 4];
        pmem.read_config(u64::MAX - 1, &mut far);
        assert_eq!(far, [0u8; 4]);
    }

    #[test]
    fn pmem_answers_a_flush_with_zero_and_any_other_request_with_one() {
        let mem = make_mem();
        let irq = CountIrq(AtomicUsize::new(0));
        let mut t = bring_up(&mem, &irq);
        queue_requests(&mem, &[VIRTIO_PMEM_REQ_TYPE_FLUSH, 1, u32::MAX], 4);

        assert!(!t.notify_queue(0, &mem, &irq));
        assert_eq!(used_idx(&mem), 3);
        assert_eq!(
            [response(&mem, 0), response(&mem, 1), response(&mem, 2)],
            [0, 1, 1]
        );
        assert_eq!(irq.0.load(Ordering::Acquire), 1);
        for i in 0..3u64 {
            let mut elem = [0u8; 8];
            mem.read(GuestAddress(USED + 4 + i * 8), &mut elem)
                .expect("used element");
            assert_eq!(
                u32::from_le_bytes(elem[0..4].try_into().expect("id")),
                i as u32 * 2
            );
            assert_eq!(u32::from_le_bytes(elem[4..8].try_into().expect("len")), 4);
        }
    }

    #[test]
    fn pmem_notify_stops_at_its_request_budget_and_says_more_is_waiting() {
        let mem = make_mem();
        let irq = CountIrq(AtomicUsize::new(0));
        let mut t = bring_up(&mem, &irq);
        const TOTAL: usize = MAX_REQUESTS_PER_NOTIFY + 3;
        queue_requests(&mem, &[VIRTIO_PMEM_REQ_TYPE_FLUSH; TOTAL], 4);

        assert!(t.notify_queue(0, &mem, &irq));
        assert_eq!(usize::from(used_idx(&mem)), MAX_REQUESTS_PER_NOTIFY);
        assert!(!t.notify_queue(0, &mem, &irq));
        assert_eq!(usize::from(used_idx(&mem)), TOTAL);
        assert!((0..TOTAL as u64).all(|i| response(&mem, i) == 0));
        assert_eq!(irq.0.load(Ordering::Acquire), 2);
    }

    #[test]
    fn pmem_leaves_a_request_of_the_wrong_size_unanswered() {
        let mem = make_mem();
        let irq = CountIrq(AtomicUsize::new(0));
        let mut t = bring_up(&mem, &irq);
        queue_requests(&mem, &[VIRTIO_PMEM_REQ_TYPE_FLUSH], 2);

        assert!(!t.notify_queue(0, &mem, &irq));
        assert_eq!(used_idx(&mem), 0);
        assert_eq!(response(&mem, 0), 0xdead_beef);
        assert_eq!(irq.0.load(Ordering::Acquire), 0);
    }
}
