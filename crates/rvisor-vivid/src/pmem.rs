//! Virtio pmem device: a range of guest physical memory the guest uses as a persistent-memory
//! disk (`/dev/pmemN`), which a filesystem mounted with `dax` maps into processes without a copy.

use crate::device::{Interrupt, VirtioDevice, read_config_slice};
use crate::error::Error;
use crate::mem::{GuestAddress, GuestMemory};
use crate::queue::Queue;

/// Virtio device type for pmem.
pub const VIRTIO_ID_PMEM: u32 = 27;

/// The guest maps the range in units of this size, so its start and length are multiples of it.
pub const PMEM_ALIGN: u64 = 2 * 1024 * 1024;

const VIRTIO_PMEM_REQ_TYPE_FLUSH: u32 = 0;
const QUEUE_SIZE: u16 = 64;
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
        read_config_slice(&self.config, offset, data);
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
#[path = "pmem_test.rs"]
mod tests;
