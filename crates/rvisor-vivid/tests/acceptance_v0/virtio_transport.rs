use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_vivid::mmio::{
    INTERRUPT_CONFIG, INTERRUPT_VRING, REG_CONFIG, REG_CONFIG_GENERATION, REG_DEVICE_FEATURES,
    REG_DEVICE_FEATURES_SEL, REG_DEVICE_ID, REG_INTERRUPT_ACK, REG_INTERRUPT_STATUS,
    REG_MAGIC_VALUE, REG_QUEUE_NOTIFY, REG_QUEUE_NUM_MAX, REG_QUEUE_READY, REG_QUEUE_SEL,
    REG_STATUS, REG_VENDOR_ID, REG_VERSION, STATUS_ACKNOWLEDGE, STATUS_DEVICE_NEEDS_RESET,
    STATUS_DRIVER, STATUS_DRIVER_OK, STATUS_FEATURES_OK, VIRTIO_F_VERSION_1, VIRTIO_MMIO_MAGIC,
    VIRTIO_MMIO_VENDOR_ID, VIRTIO_MMIO_VERSION, VIRTIO_RING_F_EVENT_IDX,
    VIRTIO_RING_F_INDIRECT_DESC,
};
use rvisor_vivid::queue::{
    VIRTQ_AVAIL_F_NO_INTERRUPT, VIRTQ_DESC_F_INDIRECT, VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE,
};
use rvisor_vivid::{Error, GuestAddress, GuestMemory, MmioTransport, Queue};

use crate::helpers::*;

/// A driver that follows the virtio-mmio register protocol reaches `DRIVER_OK` with the features /// and queue addresses it negotiated, and a device reset returns every register to its initial value.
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
