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

    pub(crate) fn in_flight(&self) -> u16 {
        self.next_avail.wrapping_sub(self.next_used)
    }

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
#[path = "queue_test.rs"]
mod tests;
