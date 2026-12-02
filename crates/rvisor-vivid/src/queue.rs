//! Device-side split virtqueue implementation (virtio 1.2, section 2.7).
//!
//! # Security invariant: no double-reads of guest-controlled values
//!
//! Nothing in this module reads a guest-controlled value twice. Every index, flag word, and
//! 16-byte descriptor is copied out of guest memory once into host-local storage, validated
//! solely from that copy, and acted on solely from that copy.

use core::sync::atomic::{Ordering, fence};

use crate::error::Error;
use crate::mem::{GuestAddress, GuestMemory};

/// Maximum permitted split virtqueue size (virtio 1.2, section 2.7).
pub const MAX_QUEUE_SIZE: u16 = 32_768;

/// Descriptor flag: buffer continues via the `next` field (`VRING_DESC_F_NEXT`).
pub const VIRTQ_DESC_F_NEXT: u16 = 1;
/// Descriptor flag: buffer is device-writable (`VRING_DESC_F_WRITE`).
pub const VIRTQ_DESC_F_WRITE: u16 = 2;
/// Descriptor flag: buffer contains an indirect descriptor table (`VRING_DESC_F_INDIRECT`).
pub const VIRTQ_DESC_F_INDIRECT: u16 = 4;

/// Available ring flag: driver asks the device not to interrupt (`VRING_AVAIL_F_NO_INTERRUPT`).
pub const VIRTQ_AVAIL_F_NO_INTERRUPT: u16 = 1;
/// Used ring flag: device advises the driver not to notify (`VRING_USED_F_NO_NOTIFY`).
pub const VIRTQ_USED_F_NO_NOTIFY: u16 = 1;

/// Required byte alignment of the descriptor table (`VRING_DESC_ALIGN_SIZE`).
pub const DESC_ALIGN: u64 = 16;
/// Required byte alignment of the available ring (`VRING_AVAIL_ALIGN_SIZE`).
pub const AVAIL_ALIGN: u64 = 2;
/// Required byte alignment of the used ring (`VRING_USED_ALIGN_SIZE`).
pub const USED_ALIGN: u64 = 4;

const DESC_SIZE: u64 = 16;
const AVAIL_HEADER_AND_EVENT_BYTES: u64 = 6;
const AVAIL_RING_OFFSET: u64 = 4;
const AVAIL_IDX_OFFSET: u64 = 2;
const USED_HEADER_AND_EVENT_BYTES: u64 = 6;
const USED_RING_OFFSET: u64 = 4;
const USED_IDX_OFFSET: u64 = 2;
const USED_ELEM_SIZE: u64 = 8;

/// One validated guest buffer belonging to a [`DescriptorChain`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct Buffer {
    /// Guest physical start address of the buffer.
    pub addr: GuestAddress,
    /// Non-zero byte length of the buffer.
    pub len: u32,
}

/// A validated descriptor chain popped from a [`Queue`].
///
/// Every buffer in `readable` and `writable` was copied once from guest memory, verified to have
/// non-zero length, non-overflowing bounds wholly inside guest RAM, and totals within the caller's
/// limits. Neither `Vec`'s capacity exceeds the queue size.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DescriptorChain {
    /// Head descriptor index to pass back to [`Queue::push_used`].
    pub head: u16,
    /// Device-readable buffers in descriptor order.
    pub readable: Vec<Buffer>,
    /// Device-writable buffers in descriptor order.
    pub writable: Vec<Buffer>,
}

/// Device-side state for one split virtqueue.
///
/// An error returned by [`Queue::pop`] is sticky: the queue marks itself faulted and refuses all
/// further operations until [`Queue::reset`] is called. The owning [`crate::MmioTransport`]
/// enforces this at the device level by setting `DEVICE_NEEDS_RESET` and refusing further work
/// until the driver resets the device.
#[derive(Clone, Debug)]
pub struct Queue {
    max_size: u16,
    configured_size: u32,
    size: u16,
    ready: bool,
    faulted: bool,
    desc_table: GuestAddress,
    avail_ring: GuestAddress,
    used_ring: GuestAddress,
    next_avail: u16,
    next_used: u16,
}

#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct QueueState {
    pub configured_size: u32,
    pub ready: bool,
    pub faulted: bool,
    pub desc_table: GuestAddress,
    pub avail_ring: GuestAddress,
    pub used_ring: GuestAddress,
    pub next_avail: u16,
    pub next_used: u16,
}

impl Queue {
    /// Creates a new unconfigured virtqueue with the given maximum size.
    ///
    /// Fails with [`Error::InvalidQueueSize`] if `max_size` is zero, not a power of two, or
    /// greater than [`MAX_QUEUE_SIZE`].
    pub fn new(max_size: u16) -> Result<Self, Error> {
        if max_size == 0 || !max_size.is_power_of_two() || max_size > MAX_QUEUE_SIZE {
            return Err(Error::InvalidQueueSize(u32::from(max_size)));
        }
        Ok(Self {
            max_size,
            configured_size: 0,
            size: 0,
            ready: false,
            faulted: false,
            desc_table: GuestAddress(0),
            avail_ring: GuestAddress(0),
            used_ring: GuestAddress(0),
            next_avail: 0,
            next_used: 0,
        })
    }

    /// Returns the maximum queue size advertised by the device.
    #[inline]
    pub fn max_size(&self) -> u16 {
        self.max_size
    }

    /// Returns the active queue size (`0` while not ready).
    #[inline]
    pub fn size(&self) -> u16 {
        self.size
    }

    /// Returns `true` if the queue passed validation and is marked ready.
    #[inline]
    pub fn is_ready(&self) -> bool {
        self.ready
    }

    /// Returns `true` if a sticky error occurred on this queue and a device reset is required.
    #[inline]
    pub fn is_faulted(&self) -> bool {
        self.faulted
    }

    #[cfg(any(test, target_arch = "x86_64"))]
    pub(crate) fn in_flight(&self) -> u16 {
        self.next_avail.wrapping_sub(self.next_used)
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn snapshot(&self) -> QueueState {
        QueueState {
            configured_size: self.configured_size,
            ready: self.ready,
            faulted: self.faulted,
            desc_table: self.desc_table,
            avail_ring: self.avail_ring,
            used_ring: self.used_ring,
            next_avail: self.next_avail,
            next_used: self.next_used,
        }
    }

    /// Checks a saved queue against `check_range` and returns its negotiated size (0 if not ready).
    #[cfg(target_arch = "x86_64")]
    fn checked_state_size<F>(
        max_size: u16,
        state: QueueState,
        check_range: F,
        transport_halted: bool,
        transport_needs_reset: bool,
    ) -> Result<u16, Error>
    where
        F: FnMut(GuestAddress, u64) -> Result<(), Error>,
    {
        if !state.ready {
            if state.faulted {
                return Err(Error::SnapshotMalformed("unready virtqueue is faulted"));
            }
            if state.next_avail != 0 || state.next_used != 0 {
                return Err(Error::SnapshotMalformed(
                    "unready virtqueue has non-zero ring indices",
                ));
            }
            return Ok(0);
        }
        if state.faulted && !transport_needs_reset {
            return Err(Error::SnapshotMalformed(
                "faulted virtqueue without DEVICE_NEEDS_RESET",
            ));
        }
        let mut candidate = Queue::new(max_size)?;
        candidate.configured_size = state.configured_size;
        candidate.desc_table = state.desc_table;
        candidate.avail_ring = state.avail_ring;
        candidate.used_ring = state.used_ring;
        let size = candidate.validate_areas(check_range)?;
        let in_flight = state.next_avail.wrapping_sub(state.next_used);
        if !transport_halted && in_flight != 0 {
            return Err(Error::SnapshotMalformed(
                "non-halted virtqueue has in-flight chains",
            ));
        }
        if in_flight > size {
            return Err(Error::SnapshotMalformed(
                "virtqueue in-flight count exceeds queue size",
            ));
        }
        Ok(size)
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn validate_state_against_regions(
        max_size: u16,
        state: QueueState,
        regions: &[(GuestAddress, u64)],
        transport_halted: bool,
        transport_needs_reset: bool,
    ) -> Result<u16, Error> {
        Self::checked_state_size(
            max_size,
            state,
            |addr, len| check_range_in_regions(regions, addr, len),
            transport_halted,
            transport_needs_reset,
        )
    }

    #[cfg(target_arch = "x86_64")]
    pub(crate) fn restore(
        &mut self,
        state: QueueState,
        mem: &GuestMemory,
        transport_halted: bool,
        transport_needs_reset: bool,
    ) -> Result<(), Error> {
        let size = Self::checked_state_size(
            self.max_size,
            state,
            |addr, len| mem.check_range(addr, len),
            transport_halted,
            transport_needs_reset,
        )?;
        self.configured_size = state.configured_size;
        self.size = size;
        self.ready = state.ready;
        self.faulted = state.faulted;
        self.desc_table = state.desc_table;
        self.avail_ring = state.avail_ring;
        self.used_ring = state.used_ring;
        self.next_avail = state.next_avail;
        self.next_used = state.next_used;
        Ok(())
    }

    /// Returns the configured descriptor table guest physical address.
    #[inline]
    pub fn desc_table(&self) -> GuestAddress {
        self.desc_table
    }

    /// Returns the configured available ring (driver area) guest physical address.
    #[inline]
    pub fn avail_ring(&self) -> GuestAddress {
        self.avail_ring
    }

    /// Returns the configured used ring (device area) guest physical address.
    #[inline]
    pub fn used_ring(&self) -> GuestAddress {
        self.used_ring
    }

    /// Sets the requested queue size (ignored if the queue is already ready).
    pub fn set_size(&mut self, size: u32) {
        if !self.ready {
            self.configured_size = size;
        }
    }

    /// Sets the descriptor table guest physical address (ignored if the queue is already ready).
    pub fn set_desc_table(&mut self, addr: GuestAddress) {
        if !self.ready {
            self.desc_table = addr;
        }
    }

    /// Sets the available ring (driver area) guest physical address (ignored if already ready).
    pub fn set_avail_ring(&mut self, addr: GuestAddress) {
        if !self.ready {
            self.avail_ring = addr;
        }
    }

    /// Sets the used ring (device area) guest physical address (ignored if already ready).
    pub fn set_used_ring(&mut self, addr: GuestAddress) {
        if !self.ready {
            self.used_ring = addr;
        }
    }

    pub(crate) fn set_desc_low(&mut self, low: u32) {
        if !self.ready {
            self.desc_table = GuestAddress((self.desc_table.0 & !0xffff_ffff) | u64::from(low));
        }
    }

    pub(crate) fn set_desc_high(&mut self, high: u32) {
        if !self.ready {
            self.desc_table =
                GuestAddress((self.desc_table.0 & 0xffff_ffff) | (u64::from(high) << 32));
        }
    }

    pub(crate) fn set_avail_low(&mut self, low: u32) {
        if !self.ready {
            self.avail_ring = GuestAddress((self.avail_ring.0 & !0xffff_ffff) | u64::from(low));
        }
    }

    pub(crate) fn set_avail_high(&mut self, high: u32) {
        if !self.ready {
            self.avail_ring =
                GuestAddress((self.avail_ring.0 & 0xffff_ffff) | (u64::from(high) << 32));
        }
    }

    pub(crate) fn set_used_low(&mut self, low: u32) {
        if !self.ready {
            self.used_ring = GuestAddress((self.used_ring.0 & !0xffff_ffff) | u64::from(low));
        }
    }

    pub(crate) fn set_used_high(&mut self, high: u32) {
        if !self.ready {
            self.used_ring =
                GuestAddress((self.used_ring.0 & 0xffff_ffff) | (u64::from(high) << 32));
        }
    }

    /// Resets the queue configuration, readiness, fault state, and ring indices to initial values.
    pub fn reset(&mut self) {
        self.configured_size = 0;
        self.size = 0;
        self.ready = false;
        self.faulted = false;
        self.desc_table = GuestAddress(0);
        self.avail_ring = GuestAddress(0);
        self.used_ring = GuestAddress(0);
        self.next_avail = 0;
        self.next_used = 0;
    }

    /// Validates the configured size, area alignments, guest RAM containment, and non-overlap of
    /// the descriptor, available, and used areas.
    pub fn validate(&self, mem: &GuestMemory) -> Result<(), Error> {
        self.validate_areas(|addr, len| mem.check_range(addr, len))
            .map(|_| ())
    }

    fn validate_areas<F>(&self, mut check_range: F) -> Result<u16, Error>
    where
        F: FnMut(GuestAddress, u64) -> Result<(), Error>,
    {
        let size = self.validated_size()?;
        let size_u64 = u64::from(size);

        if !self.desc_table.is_aligned(DESC_ALIGN) {
            return Err(Error::UnalignedQueueArea {
                area: "desc",
                addr: self.desc_table.0,
                align: DESC_ALIGN,
            });
        }
        if !self.avail_ring.is_aligned(AVAIL_ALIGN) {
            return Err(Error::UnalignedQueueArea {
                area: "avail",
                addr: self.avail_ring.0,
                align: AVAIL_ALIGN,
            });
        }
        if !self.used_ring.is_aligned(USED_ALIGN) {
            return Err(Error::UnalignedQueueArea {
                area: "used",
                addr: self.used_ring.0,
                align: USED_ALIGN,
            });
        }

        let desc_len = size_u64
            .checked_mul(DESC_SIZE)
            .ok_or(Error::InvalidQueueSize(self.configured_size))?;
        let avail_len = size_u64
            .checked_mul(2)
            .and_then(|v| v.checked_add(AVAIL_HEADER_AND_EVENT_BYTES))
            .ok_or(Error::InvalidQueueSize(self.configured_size))?;
        let used_len = size_u64
            .checked_mul(USED_ELEM_SIZE)
            .and_then(|v| v.checked_add(USED_HEADER_AND_EVENT_BYTES))
            .ok_or(Error::InvalidQueueSize(self.configured_size))?;

        check_range(self.desc_table, desc_len)?;
        check_range(self.avail_ring, avail_len)?;
        check_range(self.used_ring, used_len)?;

        let desc_end = self
            .desc_table
            .0
            .checked_add(desc_len)
            .ok_or(Error::AddressOverflow {
                addr: self.desc_table.0,
                len: desc_len,
            })?;
        let avail_end = self
            .avail_ring
            .0
            .checked_add(avail_len)
            .ok_or(Error::AddressOverflow {
                addr: self.avail_ring.0,
                len: avail_len,
            })?;
        let used_end = self
            .used_ring
            .0
            .checked_add(used_len)
            .ok_or(Error::AddressOverflow {
                addr: self.used_ring.0,
                len: used_len,
            })?;

        if ranges_overlap(self.desc_table.0, desc_end, self.avail_ring.0, avail_end)
            || ranges_overlap(self.desc_table.0, desc_end, self.used_ring.0, used_end)
            || ranges_overlap(self.avail_ring.0, avail_end, self.used_ring.0, used_end)
        {
            return Err(Error::OverlappingQueueAreas);
        }

        Ok(size)
    }

    /// Validates this queue against `mem` and marks it ready on success.
    ///
    /// If validation fails, the queue remains not ready.
    pub fn try_set_ready(&mut self, mem: &GuestMemory) -> Result<(), Error> {
        self.validate(mem)?;
        let size = self.validated_size()?;
        self.size = size;
        self.ready = true;
        Ok(())
    }

    fn validated_size(&self) -> Result<u16, Error> {
        let size = u16::try_from(self.configured_size)
            .map_err(|_| Error::InvalidQueueSize(self.configured_size))?;
        if size == 0 || !size.is_power_of_two() || size > self.max_size || size > MAX_QUEUE_SIZE {
            return Err(Error::InvalidQueueSize(self.configured_size));
        }
        Ok(size)
    }

    /// Pops the next available descriptor chain, enforcing `max_readable` and `max_writable`
    /// total byte limits across the chain.
    ///
    /// Returns `Ok(None)` when no new buffers are available. Any error on a ready queue sets the
    /// queue's sticky fault flag until [`Self::reset`].
    pub fn pop(
        &mut self,
        mem: &GuestMemory,
        max_readable: u64,
        max_writable: u64,
    ) -> Result<Option<DescriptorChain>, Error> {
        match self.pop_inner(mem, max_readable, max_writable) {
            Ok(chain) => Ok(chain),
            Err(err) => {
                if self.ready {
                    self.faulted = true;
                }
                Err(err)
            }
        }
    }

    fn pop_inner(
        &mut self,
        mem: &GuestMemory,
        max_readable: u64,
        max_writable: u64,
    ) -> Result<Option<DescriptorChain>, Error> {
        if self.faulted {
            return Err(Error::QueueFaulted);
        }
        if !self.ready {
            return Err(Error::QueueNotReady);
        }
        let size = self.size;
        let max_cap = usize::from(size);

        let avail_idx_addr =
            self.avail_ring
                .checked_add(AVAIL_IDX_OFFSET)
                .ok_or(Error::AddressOverflow {
                    addr: self.avail_ring.0,
                    len: AVAIL_IDX_OFFSET,
                })?;
        // Single Acquire load of `avail.idx` synchronizes with the driver's Release store.
        let avail_idx = mem.load_u16(avail_idx_addr, Ordering::Acquire)?;
        let pending = avail_idx.wrapping_sub(self.next_avail);
        if pending == 0 {
            return Ok(None);
        }
        // Virtio 1.2 section 2.7.13: at most `size` buffers may be outstanding between
        // `next_used` and `avail.idx`; summing `in_flight + pending` also rejects a driver
        // moving `avail.idx` backwards into `[next_used, next_avail)`.
        let in_flight = self.next_avail.wrapping_sub(self.next_used);
        if u32::from(in_flight) + u32::from(pending) > u32::from(size) {
            return Err(Error::AvailIndexOutOfBounds {
                avail_idx,
                next_avail: self.next_avail,
                size,
            });
        }

        let ring_slot = u64::from(self.next_avail & (size - 1));
        let ring_offset = ring_slot
            .checked_mul(2)
            .and_then(|v| v.checked_add(AVAIL_RING_OFFSET))
            .ok_or(Error::AddressOverflow {
                addr: self.avail_ring.0,
                len: AVAIL_RING_OFFSET,
            })?;
        let head_addr = self
            .avail_ring
            .checked_add(ring_offset)
            .ok_or(Error::AddressOverflow {
                addr: self.avail_ring.0,
                len: ring_offset,
            })?;
        // Single load of the head index from the available ring.
        let head = mem.load_u16(head_addr, Ordering::Relaxed)?;

        let mut readable = Vec::new();
        let mut writable = Vec::new();
        let mut seen_writable = false;
        let mut total_readable: u64 = 0;
        let mut total_writable: u64 = 0;
        let mut count: u16 = 0;
        let mut idx = head;
        let mut desc_bytes = [0u8; 16];

        loop {
            if idx >= size {
                return Err(Error::DescriptorIndexOutOfBounds { index: idx, size });
            }
            if count >= size {
                return Err(Error::ChainTooLong { max: size });
            }
            count += 1;

            let desc_offset =
                u64::from(idx)
                    .checked_mul(DESC_SIZE)
                    .ok_or(Error::AddressOverflow {
                        addr: self.desc_table.0,
                        len: DESC_SIZE,
                    })?;
            let desc_addr =
                self.desc_table
                    .checked_add(desc_offset)
                    .ok_or(Error::AddressOverflow {
                        addr: self.desc_table.0,
                        len: desc_offset,
                    })?;

            // Copy the 16-byte descriptor out of guest RAM exactly once.
            mem.read(desc_addr, &mut desc_bytes)?;
            let [
                b0,
                b1,
                b2,
                b3,
                b4,
                b5,
                b6,
                b7,
                l0,
                l1,
                l2,
                l3,
                f0,
                f1,
                n0,
                n1,
            ] = desc_bytes;
            let buf_addr = GuestAddress(u64::from_le_bytes([b0, b1, b2, b3, b4, b5, b6, b7]));
            let buf_len = u32::from_le_bytes([l0, l1, l2, l3]);
            let flags = u16::from_le_bytes([f0, f1]);
            let next = u16::from_le_bytes([n0, n1]);

            if (flags & VIRTQ_DESC_F_INDIRECT) != 0 {
                return Err(Error::IndirectDescriptorUnsupported);
            }
            if buf_len == 0 {
                return Err(Error::ZeroLengthDescriptor);
            }
            mem.check_range(buf_addr, u64::from(buf_len))?;

            let buf = Buffer {
                addr: buf_addr,
                len: buf_len,
            };

            if (flags & VIRTQ_DESC_F_WRITE) != 0 {
                seen_writable = true;
                total_writable = total_writable.checked_add(u64::from(buf_len)).ok_or(
                    Error::ChainLengthLimitExceeded {
                        kind: "writable",
                        total: u64::MAX,
                        limit: max_writable,
                    },
                )?;
                if total_writable > max_writable {
                    return Err(Error::ChainLengthLimitExceeded {
                        kind: "writable",
                        total: total_writable,
                        limit: max_writable,
                    });
                }
                push_bounded(&mut writable, buf, max_cap);
            } else {
                if seen_writable {
                    return Err(Error::ReadAfterWriteDescriptor);
                }
                total_readable = total_readable.checked_add(u64::from(buf_len)).ok_or(
                    Error::ChainLengthLimitExceeded {
                        kind: "readable",
                        total: u64::MAX,
                        limit: max_readable,
                    },
                )?;
                if total_readable > max_readable {
                    return Err(Error::ChainLengthLimitExceeded {
                        kind: "readable",
                        total: total_readable,
                        limit: max_readable,
                    });
                }
                push_bounded(&mut readable, buf, max_cap);
            }

            if (flags & VIRTQ_DESC_F_NEXT) != 0 {
                idx = next;
            } else {
                break;
            }
        }

        self.next_avail = self.next_avail.wrapping_add(1);
        Ok(Some(DescriptorChain {
            head,
            readable,
            writable,
        }))
    }

    /// Publishes one completed descriptor chain to the used ring with `Release` ordering.
    ///
    /// Returns [`Error::NoOutstandingBuffers`] without faulting the queue when no popped buffer is
    /// awaiting completion.
    pub fn push_used(
        &mut self,
        mem: &GuestMemory,
        head: u16,
        written_len: u32,
    ) -> Result<(), Error> {
        if self.faulted {
            return Err(Error::QueueFaulted);
        }
        if !self.ready {
            return Err(Error::QueueNotReady);
        }
        if self.next_used == self.next_avail {
            return Err(Error::NoOutstandingBuffers);
        }
        let size = self.size;
        if head >= size {
            return Err(Error::DescriptorIndexOutOfBounds { index: head, size });
        }

        let slot = u64::from(self.next_used & (size - 1));
        let elem_offset = slot
            .checked_mul(USED_ELEM_SIZE)
            .and_then(|v| v.checked_add(USED_RING_OFFSET))
            .ok_or(Error::AddressOverflow {
                addr: self.used_ring.0,
                len: USED_RING_OFFSET,
            })?;
        let elem_addr = self
            .used_ring
            .checked_add(elem_offset)
            .ok_or(Error::AddressOverflow {
                addr: self.used_ring.0,
                len: elem_offset,
            })?;
        let len_addr = elem_addr.checked_add(4).ok_or(Error::AddressOverflow {
            addr: elem_addr.0,
            len: 4,
        })?;
        let used_idx_addr =
            self.used_ring
                .checked_add(USED_IDX_OFFSET)
                .ok_or(Error::AddressOverflow {
                    addr: self.used_ring.0,
                    len: USED_IDX_OFFSET,
                })?;

        mem.store_u32(elem_addr, u32::from(head), Ordering::Relaxed)?;
        mem.store_u32(len_addr, written_len, Ordering::Relaxed)?;

        let new_used = self.next_used.wrapping_add(1);
        mem.store_u16(used_idx_addr, new_used, Ordering::Release)?;
        self.next_used = new_used;
        Ok(())
    }

    /// Returns `true` if `avail.idx` differs from the device's `next_avail` index.
    ///
    /// Performs a single `Acquire` load of `avail.idx` without faulting the queue or advancing
    /// queue indices. Callers must still validate any subsequent [`Self::pop`].
    pub fn has_available(&self, mem: &GuestMemory) -> Result<bool, Error> {
        if self.faulted {
            return Err(Error::QueueFaulted);
        }
        if !self.ready {
            return Err(Error::QueueNotReady);
        }
        let avail_idx_addr =
            self.avail_ring
                .checked_add(AVAIL_IDX_OFFSET)
                .ok_or(Error::AddressOverflow {
                    addr: self.avail_ring.0,
                    len: AVAIL_IDX_OFFSET,
                })?;
        let avail_idx = mem.load_u16(avail_idx_addr, Ordering::Acquire)?;
        Ok(avail_idx != self.next_avail)
    }

    /// Returns `true` if the driver wants a used-buffer interrupt (`VIRTQ_AVAIL_F_NO_INTERRUPT`
    /// clear in `avail.flags`).
    pub fn needs_notification(&self, mem: &GuestMemory) -> Result<bool, Error> {
        if self.faulted {
            return Err(Error::QueueFaulted);
        }
        if !self.ready {
            return Err(Error::QueueNotReady);
        }
        // Order the prior Release store of `used.idx` before reading `avail.flags`.
        fence(Ordering::SeqCst);
        let flags = mem.load_u16(self.avail_ring, Ordering::Acquire)?;
        Ok((flags & VIRTQ_AVAIL_F_NO_INTERRUPT) == 0)
    }
}

#[cfg(target_arch = "x86_64")]
fn check_range_in_regions(
    regions: &[(GuestAddress, u64)],
    addr: GuestAddress,
    len: u64,
) -> Result<(), Error> {
    let end = addr
        .0
        .checked_add(len)
        .ok_or(Error::AddressOverflow { addr: addr.0, len })?;
    for &(base, region_len) in regions {
        let Some(region_end) = base.0.checked_add(region_len) else {
            continue;
        };
        if addr.0 >= base.0 && addr.0 < region_end && end <= region_end {
            return Ok(());
        }
    }
    Err(Error::OutOfRange { addr: addr.0, len })
}

#[inline]
const fn ranges_overlap(a_start: u64, a_end: u64, b_start: u64, b_end: u64) -> bool {
    a_start < b_end && b_start < a_end
}

#[inline]
fn push_bounded(vec: &mut Vec<Buffer>, buf: Buffer, max_cap: usize) {
    if vec.len() == vec.capacity() {
        let next_cap = if vec.capacity() == 0 {
            max_cap.min(4)
        } else {
            vec.capacity().saturating_mul(2).min(max_cap)
        };
        let additional = next_cap.saturating_sub(vec.len());
        if additional > 0 {
            vec.reserve_exact(additional);
        }
    }
    vec.push(buf);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use rvisor_kernel_core::Host;
    use rvisor_kernel_platform::{BackingRegistry, GuestRam, LinuxHost};

    const RAM_BASE: u64 = 0x1_0000;
    const RAM_SIZE: usize = 64 * 1024;
    const DESC_ADDR: u64 = RAM_BASE + 0x1000;
    const AVAIL_ADDR: u64 = RAM_BASE + 0x2000;
    const USED_ADDR: u64 = RAM_BASE + 0x3000;
    const DATA_ADDR: u64 = RAM_BASE + 0x4000;

    fn make_mem() -> GuestMemory {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(RAM_SIZE).expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
        host.release_region(region.id).expect("release_region");
        GuestMemory::new([(GuestAddress(RAM_BASE), Arc::new(ram))]).expect("GuestMemory::new")
    }

    fn write_desc(mem: &GuestMemory, index: u16, addr: u64, len: u32, flags: u16, next: u16) {
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&addr.to_le_bytes());
        raw[8..12].copy_from_slice(&len.to_le_bytes());
        raw[12..14].copy_from_slice(&flags.to_le_bytes());
        raw[14..16].copy_from_slice(&next.to_le_bytes());
        mem.write(GuestAddress(DESC_ADDR + u64::from(index) * 16), &raw)
            .expect("write desc");
    }

    fn make_ready_queue(mem: &GuestMemory, size: u16) -> Queue {
        let mut q = Queue::new(size).expect("Queue::new");
        q.set_size(u32::from(size));
        q.set_desc_table(GuestAddress(DESC_ADDR));
        q.set_avail_ring(GuestAddress(AVAIL_ADDR));
        q.set_used_ring(GuestAddress(USED_ADDR));
        q.try_set_ready(mem).expect("try_set_ready");
        q
    }

    #[test]
    fn queue_new_rejects_invalid_max_sizes() {
        assert_eq!(Queue::new(0).err(), Some(Error::InvalidQueueSize(0)));
        assert_eq!(Queue::new(3).err(), Some(Error::InvalidQueueSize(3)));
        assert_eq!(
            Queue::new(32_769).err(),
            Some(Error::InvalidQueueSize(32_769))
        );
        assert!(Queue::new(1).is_ok());
        assert!(Queue::new(MAX_QUEUE_SIZE).is_ok());
    }

    #[test]
    fn validate_checks_alignment_bounds_size_and_overlap() {
        let mem = make_mem();
        let mut q = Queue::new(16).expect("Queue::new");
        assert_eq!(q.validate(&mem), Err(Error::InvalidQueueSize(0)));

        q.set_size(32);
        assert_eq!(q.validate(&mem), Err(Error::InvalidQueueSize(32)));

        q.set_size(12);
        assert_eq!(q.validate(&mem), Err(Error::InvalidQueueSize(12)));

        q.set_size(65_536 + 16);
        assert_eq!(q.validate(&mem), Err(Error::InvalidQueueSize(65_536 + 16)));

        q.set_size(16);
        q.set_desc_table(GuestAddress(DESC_ADDR + 8));
        q.set_avail_ring(GuestAddress(AVAIL_ADDR));
        q.set_used_ring(GuestAddress(USED_ADDR));
        assert_eq!(
            q.validate(&mem),
            Err(Error::UnalignedQueueArea {
                area: "desc",
                addr: DESC_ADDR + 8,
                align: 16,
            })
        );

        q.set_desc_table(GuestAddress(DESC_ADDR));
        q.set_avail_ring(GuestAddress(AVAIL_ADDR + 1));
        assert_eq!(
            q.validate(&mem),
            Err(Error::UnalignedQueueArea {
                area: "avail",
                addr: AVAIL_ADDR + 1,
                align: 2,
            })
        );

        q.set_avail_ring(GuestAddress(AVAIL_ADDR));
        q.set_used_ring(GuestAddress(USED_ADDR + 2));
        assert_eq!(
            q.validate(&mem),
            Err(Error::UnalignedQueueArea {
                area: "used",
                addr: USED_ADDR + 2,
                align: 4,
            })
        );

        // Overlapping desc and avail.
        q.set_used_ring(GuestAddress(USED_ADDR));
        q.set_avail_ring(GuestAddress(DESC_ADDR + 16));
        assert_eq!(q.validate(&mem), Err(Error::OverlappingQueueAreas));

        // Out of guest RAM.
        q.set_avail_ring(GuestAddress(AVAIL_ADDR));
        q.set_used_ring(GuestAddress(RAM_BASE + RAM_SIZE as u64 - 4));
        assert!(matches!(q.validate(&mem), Err(Error::OutOfRange { .. })));

        // Valid.
        q.set_used_ring(GuestAddress(USED_ADDR));
        assert_eq!(q.try_set_ready(&mem), Ok(()));
        assert!(q.is_ready());
        assert_eq!(q.size(), 16);
    }

    #[test]
    fn pop_push_used_wraps_u16_indices_and_honours_no_interrupt() {
        let mem = make_mem();
        let mut q = make_ready_queue(&mem, 4);
        q.next_avail = u16::MAX - 1;
        q.next_used = u16::MAX - 1;

        write_desc(&mem, 0, DATA_ADDR, 64, VIRTQ_DESC_F_NEXT, 1);
        write_desc(&mem, 1, DATA_ADDR + 64, 32, VIRTQ_DESC_F_WRITE, 0);

        for i in 0u16..4 {
            let idx = (u16::MAX - 1).wrapping_add(i);
            let slot = u64::from(idx & 3);
            mem.store_u16(
                GuestAddress(AVAIL_ADDR + 4 + slot * 2),
                0,
                Ordering::Relaxed,
            )
            .expect("avail ring");
        }
        mem.store_u16(
            GuestAddress(AVAIL_ADDR + 2),
            (u16::MAX - 1).wrapping_add(4),
            Ordering::Release,
        )
        .expect("avail.idx");

        for i in 0u16..4 {
            let chain = q
                .pop(&mem, 1024, 1024)
                .expect("pop")
                .expect("chain present");
            assert_eq!(chain.head, 0);
            assert_eq!(chain.readable.len(), 1);
            assert_eq!(chain.writable.len(), 1);
            assert!(chain.readable.capacity() <= 4);
            assert!(chain.writable.capacity() <= 4);

            q.push_used(&mem, chain.head, 16 + u32::from(i))
                .expect("push_used");
        }
        assert_eq!(q.pop(&mem, 1024, 1024), Ok(None));
        assert_eq!(
            mem.load_u16(GuestAddress(USED_ADDR + 2), Ordering::Acquire),
            Ok((u16::MAX - 1).wrapping_add(4))
        );

        assert_eq!(q.needs_notification(&mem), Ok(true));
        mem.store_u16(
            GuestAddress(AVAIL_ADDR),
            VIRTQ_AVAIL_F_NO_INTERRUPT,
            Ordering::Release,
        )
        .expect("set no_interrupt");
        assert_eq!(q.needs_notification(&mem), Ok(false));
    }

    #[test]
    fn vec_capacity_never_exceeds_small_queue_size() {
        let mem = make_mem();
        for size in [1u16, 2, 4] {
            let mut q = make_ready_queue(&mem, size);
            for i in 0..size {
                let flags = if i + 1 < size { VIRTQ_DESC_F_NEXT } else { 0 };
                write_desc(&mem, i, DATA_ADDR + u64::from(i) * 16, 16, flags, i + 1);
            }
            mem.store_u16(GuestAddress(AVAIL_ADDR + 4), 0, Ordering::Relaxed)
                .expect("avail ring");
            mem.store_u16(GuestAddress(AVAIL_ADDR + 2), 1, Ordering::Release)
                .expect("avail idx");

            let chain = q.pop(&mem, 4096, 4096).expect("pop").expect("chain");
            assert_eq!(chain.readable.len(), usize::from(size));
            assert!(chain.readable.capacity() <= usize::from(size));
            assert!(chain.writable.capacity() <= usize::from(size));
        }
    }

    #[test]
    fn pop_enforces_outstanding_buffer_bound_across_held_chains() {
        let mem = make_mem();
        let mut q = make_ready_queue(&mem, 4);
        write_desc(&mem, 0, DATA_ADDR, 64, 0, 0);

        for slot in 0u64..4 {
            mem.store_u16(
                GuestAddress(AVAIL_ADDR + 4 + slot * 2),
                0,
                Ordering::Relaxed,
            )
            .expect("avail ring");
        }
        // Hold 2 popped chains without calling push_used, then submit and hold 2 more (total 4).
        mem.store_u16(GuestAddress(AVAIL_ADDR + 2), 2, Ordering::Release)
            .expect("avail.idx = 2");
        assert!(q.pop(&mem, 1024, 1024).expect("pop 1").is_some());
        assert!(q.pop(&mem, 1024, 1024).expect("pop 2").is_some());
        assert_eq!(q.pop(&mem, 1024, 1024), Ok(None));

        mem.store_u16(GuestAddress(AVAIL_ADDR + 2), 4, Ordering::Release)
            .expect("avail.idx = 4");
        assert!(q.pop(&mem, 1024, 1024).expect("pop 3").is_some());
        assert!(q.pop(&mem, 1024, 1024).expect("pop 4").is_some());
        assert_eq!(q.pop(&mem, 1024, 1024), Ok(None));

        // A 5th outstanding buffer exceeds queue size 4 even though pending == 1.
        mem.store_u16(GuestAddress(AVAIL_ADDR + 2), 5, Ordering::Release)
            .expect("avail.idx = 5");
        assert_eq!(
            q.pop(&mem, 1024, 1024),
            Err(Error::AvailIndexOutOfBounds {
                avail_idx: 5,
                next_avail: 4,
                size: 4,
            })
        );
        assert!(q.is_faulted());

        // Moving avail.idx backwards into [next_used, next_avail) must also be rejected.
        let mut q2 = make_ready_queue(&mem, 4);
        mem.store_u16(GuestAddress(AVAIL_ADDR + 2), 2, Ordering::Release)
            .expect("avail.idx = 2");
        assert!(q2.pop(&mem, 1024, 1024).expect("pop 1").is_some());
        assert!(q2.pop(&mem, 1024, 1024).expect("pop 2").is_some());
        mem.store_u16(GuestAddress(AVAIL_ADDR + 2), 1, Ordering::Release)
            .expect("avail.idx = 1");
        assert_eq!(
            q2.pop(&mem, 1024, 1024),
            Err(Error::AvailIndexOutOfBounds {
                avail_idx: 1,
                next_avail: 2,
                size: 4,
            })
        );
        assert!(q2.is_faulted());

        // Wrapping across u16::MAX with held chains still enforces the bound.
        let mut q3 = make_ready_queue(&mem, 4);
        let base = u16::MAX - 1;
        q3.next_avail = base;
        q3.next_used = base;
        mem.store_u16(
            GuestAddress(AVAIL_ADDR + 2),
            base.wrapping_add(4),
            Ordering::Release,
        )
        .expect("avail.idx wrap +4");
        for _ in 0..4 {
            assert!(q3.pop(&mem, 1024, 1024).expect("pop wrap").is_some());
        }
        mem.store_u16(
            GuestAddress(AVAIL_ADDR + 2),
            base.wrapping_add(5),
            Ordering::Release,
        )
        .expect("avail.idx wrap +5");
        assert_eq!(
            q3.pop(&mem, 1024, 1024),
            Err(Error::AvailIndexOutOfBounds {
                avail_idx: base.wrapping_add(5),
                next_avail: base.wrapping_add(4),
                size: 4,
            })
        );
        assert!(q3.is_faulted());
    }

    #[test]
    fn push_used_refuses_when_nothing_outstanding_without_faulting() {
        let mem = make_mem();
        let mut q = make_ready_queue(&mem, 4);
        write_desc(&mem, 0, DATA_ADDR, 64, 0, 0);

        assert_eq!(q.push_used(&mem, 0, 0), Err(Error::NoOutstandingBuffers));
        assert!(!q.is_faulted());
        assert_eq!(
            mem.load_u16(GuestAddress(USED_ADDR + 2), Ordering::Acquire),
            Ok(0)
        );

        mem.store_u16(GuestAddress(AVAIL_ADDR + 4), 0, Ordering::Relaxed)
            .expect("avail ring[0]");
        mem.store_u16(GuestAddress(AVAIL_ADDR + 2), 1, Ordering::Release)
            .expect("avail.idx = 1");
        let chain = q.pop(&mem, 1024, 1024).expect("pop 1").expect("chain 1");
        assert_eq!(q.push_used(&mem, chain.head, 12), Ok(()));
        assert_eq!(
            mem.load_u16(GuestAddress(USED_ADDR + 2), Ordering::Acquire),
            Ok(1)
        );

        // Second push_used without a second pop fails without faulting the queue.
        assert_eq!(
            q.push_used(&mem, chain.head, 0),
            Err(Error::NoOutstandingBuffers)
        );
        assert!(!q.is_faulted());
        assert_eq!(
            mem.load_u16(GuestAddress(USED_ADDR + 2), Ordering::Acquire),
            Ok(1)
        );

        // Queue remains usable afterwards.
        mem.store_u16(GuestAddress(AVAIL_ADDR + 6), 0, Ordering::Relaxed)
            .expect("avail ring[1]");
        mem.store_u16(GuestAddress(AVAIL_ADDR + 2), 2, Ordering::Release)
            .expect("avail.idx = 2");
        let chain2 = q.pop(&mem, 1024, 1024).expect("pop 2").expect("chain 2");
        assert_eq!(q.push_used(&mem, chain2.head, 4), Ok(()));
        assert_eq!(
            mem.load_u16(GuestAddress(USED_ADDR + 2), Ordering::Acquire),
            Ok(2)
        );
    }

    #[test]
    fn has_available_tracks_avail_idx_and_queue_state() {
        let mem = make_mem();
        let mut q = Queue::new(4).expect("Queue::new");
        assert_eq!(q.has_available(&mem), Err(Error::QueueNotReady));

        q.set_size(4);
        q.set_desc_table(GuestAddress(DESC_ADDR));
        q.set_avail_ring(GuestAddress(AVAIL_ADDR));
        q.set_used_ring(GuestAddress(USED_ADDR));
        q.try_set_ready(&mem).expect("ready");
        assert_eq!(q.has_available(&mem), Ok(false));

        write_desc(&mem, 0, DATA_ADDR, 64, 0, 0);
        mem.store_u16(GuestAddress(AVAIL_ADDR + 4), 0, Ordering::Relaxed)
            .expect("avail ring");
        mem.store_u16(GuestAddress(AVAIL_ADDR + 2), 1, Ordering::Release)
            .expect("avail.idx = 1");
        assert_eq!(q.has_available(&mem), Ok(true));

        let chain = q.pop(&mem, 1024, 1024).expect("pop").expect("chain");
        q.push_used(&mem, chain.head, 0).expect("push_used");
        assert_eq!(q.has_available(&mem), Ok(false));

        // Faulting the queue makes has_available report QueueFaulted.
        mem.store_u16(GuestAddress(AVAIL_ADDR + 2), 10, Ordering::Release)
            .expect("avail.idx = 10");
        assert!(q.pop(&mem, 1024, 1024).is_err());
        assert_eq!(q.has_available(&mem), Err(Error::QueueFaulted));
    }
}
