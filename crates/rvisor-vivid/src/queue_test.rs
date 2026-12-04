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
