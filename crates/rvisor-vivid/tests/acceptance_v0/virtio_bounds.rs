use core::sync::atomic::Ordering;
use std::fs::OpenOptions;

use rvisor_vivid::block::{
    self, Block, FileBlockBackend, VIRTIO_BLK_F_FLUSH, VIRTIO_BLK_F_SEG_MAX, VIRTIO_BLK_S_OK,
    VIRTIO_BLK_T_IN, VIRTIO_BLK_T_OUT,
};
use rvisor_vivid::console::{self, Console, RX_QUEUE, TX_QUEUE};
use rvisor_vivid::mmio::{
    INTERRUPT_VRING, REG_CONFIG, REG_CONFIG_GENERATION, REG_DEVICE_FEATURES, REG_DEVICE_ID,
    REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL, REG_INTERRUPT_ACK, REG_INTERRUPT_STATUS,
    REG_MAGIC_VALUE, REG_QUEUE_DESC_HIGH, REG_QUEUE_DESC_LOW, REG_QUEUE_DEVICE_HIGH,
    REG_QUEUE_DEVICE_LOW, REG_QUEUE_DRIVER_HIGH, REG_QUEUE_DRIVER_LOW, REG_QUEUE_NOTIFY,
    REG_QUEUE_NUM, REG_QUEUE_NUM_MAX, REG_QUEUE_READY, REG_QUEUE_SEL, REG_STATUS, REG_VENDOR_ID,
    REG_VERSION, STATUS_ACKNOWLEDGE, STATUS_DEVICE_NEEDS_RESET, STATUS_DRIVER, STATUS_DRIVER_OK,
    STATUS_FAILED, STATUS_FEATURES_OK, VIRTIO_F_VERSION_1, VIRTIO_MMIO_MAGIC, VIRTIO_MMIO_VERSION,
};
use rvisor_vivid::queue::{VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE};
use rvisor_vivid::{GuestAddress, MmioTransport};

use crate::helpers::*;

/// Register accesses of the wrong width or to unassigned offsets, a queue selected past the last, /// a queue size that is zero, too large or not a power of two, ring addresses that are unaligned /// or outside guest RAM, `DRIVER_OK` before `FEATURES_OK`, and writes after the device has failed /// are each ignored or put the device in its failed state. None panics, and none enables a queue.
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
    let tmp = temp_dir("blk-bound");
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
