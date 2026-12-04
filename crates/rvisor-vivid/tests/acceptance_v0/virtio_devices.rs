use std::fs::{self, OpenOptions};
use std::io::Write as _;

use rvisor_vivid::block::{
    self, BLOCK_DEVICE_ID, Block, FileBlockBackend, VIRTIO_BLK_F_FLUSH, VIRTIO_BLK_F_RO,
    VIRTIO_BLK_F_SEG_MAX, VIRTIO_BLK_ID_BYTES, VIRTIO_BLK_S_IOERR, VIRTIO_BLK_S_OK,
    VIRTIO_BLK_S_UNSUPP, VIRTIO_BLK_T_FLUSH, VIRTIO_BLK_T_GET_ID, VIRTIO_BLK_T_IN,
    VIRTIO_BLK_T_OUT, VIRTIO_ID_BLOCK,
};
use rvisor_vivid::console::{self, Console, RX_QUEUE, TX_QUEUE, VIRTIO_ID_CONSOLE};
use rvisor_vivid::mmio::{
    INTERRUPT_CONFIG, REG_CONFIG, REG_DEVICE_FEATURES, REG_DEVICE_FEATURES_SEL, REG_DEVICE_ID,
    REG_QUEUE_NOTIFY, REG_QUEUE_NUM_MAX, REG_QUEUE_SEL, STATUS_DEVICE_NEEDS_RESET,
    VIRTIO_F_VERSION_1,
};
use rvisor_vivid::{GuestAddress, GuestMemory, MmioTransport};

use crate::helpers::*;

/// Bytes the guest writes to the console reach the host side in order, and bytes the host writes /// reach the guest, on each of two console devices independently.
#[test]
fn console_carries_bytes_both_ways_on_two_independent_devices() {
    let mem = make_guest_memory(RAM_SIZE);
    let irq_a = TestIrq::new();
    let irq_b = TestIrq::new();

    let (dev_a, handle_a) =
        Console::new(512, 512, console::DEFAULT_INPUT_QUEUE_SIZE).expect("console A");
    let (dev_b, handle_b) = Console::new(512, 512, console::QUEUE_MAX_SIZE).expect("console B");
    let mut ta = MmioTransport::new(Box::new(dev_a)).expect("transport A");
    let mut tb = MmioTransport::new(Box::new(dev_b)).expect("transport B");

    // Verify device ID, feature bits (only VIRTIO_F_VERSION_1), max queue sizes, and zero config.
    for (t, expected_rx_max) in [
        (&mut ta, console::DEFAULT_INPUT_QUEUE_SIZE),
        (&mut tb, console::QUEUE_MAX_SIZE),
    ] {
        assert_eq!(mmio_read_u32(t, REG_DEVICE_ID), VIRTIO_ID_CONSOLE);
        mmio_write_u32(t, REG_DEVICE_FEATURES_SEL, 0, &mem, &irq_a);
        assert_eq!(mmio_read_u32(t, REG_DEVICE_FEATURES), 0);
        mmio_write_u32(t, REG_DEVICE_FEATURES_SEL, 1, &mem, &irq_a);
        assert_eq!(
            mmio_read_u32(t, REG_DEVICE_FEATURES),
            (VIRTIO_F_VERSION_1 >> 32) as u32
        );
        for (q_idx, expected_max) in [
            (RX_QUEUE as u32, expected_rx_max),
            (TX_QUEUE as u32, console::QUEUE_MAX_SIZE),
        ] {
            mmio_write_u32(t, REG_QUEUE_SEL, q_idx, &mem, &irq_a);
            assert_eq!(mmio_read_u32(t, REG_QUEUE_NUM_MAX), u32::from(expected_max));
        }
        t.write(REG_CONFIG, &[0xaa; 16], &mem, &irq_a);
        let mut cfg = [0xeeu8; 16];
        t.read(REG_CONFIG, &mut cfg);
        assert_eq!(cfg, [0u8; 16]);
    }

    // Distinct queue regions for device A and device B inside the same GuestMemory.
    // Device B configures its queues at the full console::QUEUE_MAX_SIZE.
    let mut rx_a = DriverQueue::new(QueueLayout {
        size: 16,
        desc: RAM_BASE + 0x1000,
        avail: RAM_BASE + 0x2000,
        used: RAM_BASE + 0x3000,
    });
    let mut tx_a = DriverQueue::new(QueueLayout {
        size: 16,
        desc: RAM_BASE + 0x4000,
        avail: RAM_BASE + 0x5000,
        used: RAM_BASE + 0x6000,
    });
    let mut rx_b = DriverQueue::new(QueueLayout {
        size: console::QUEUE_MAX_SIZE,
        desc: RAM_BASE + 0x7000,
        avail: RAM_BASE + 0x8000,
        used: RAM_BASE + 0x9000,
    });
    let mut tx_b = DriverQueue::new(QueueLayout {
        size: console::QUEUE_MAX_SIZE,
        desc: RAM_BASE + 0xa000,
        avail: RAM_BASE + 0xb000,
        used: RAM_BASE + 0xc000,
    });
    for q in [&mut rx_a, &mut tx_a, &mut rx_b, &mut tx_b] {
        q.reset(&mem);
    }

    // Queue input for device A BEFORE device A is even activated or offered any RX chain.
    let prequeued_a = b"pre-queued-for-console-A: 0123456789abcdef";
    assert_eq!(handle_a.write_input(prequeued_a), prequeued_a.len());
    ta.host_event(&mem, &irq_a); // inactive -> no-op

    bring_up_device(
        &mut ta,
        &mem,
        &irq_a,
        VIRTIO_F_VERSION_1,
        &[
            QueueLayout {
                size: rx_a.layout.size,
                desc: rx_a.layout.desc,
                avail: rx_a.layout.avail,
                used: rx_a.layout.used,
            },
            QueueLayout {
                size: tx_a.layout.size,
                desc: tx_a.layout.desc,
                avail: tx_a.layout.avail,
                used: tx_a.layout.used,
            },
        ],
    );
    bring_up_device(
        &mut tb,
        &mem,
        &irq_b,
        VIRTIO_F_VERSION_1,
        &[
            QueueLayout {
                size: rx_b.layout.size,
                desc: rx_b.layout.desc,
                avail: rx_b.layout.avail,
                used: rx_b.layout.used,
            },
            QueueLayout {
                size: tx_b.layout.size,
                desc: tx_b.layout.desc,
                avail: tx_b.layout.avail,
                used: tx_b.layout.used,
            },
        ],
    );

    // Guest A transmits across 3 descriptors; Guest B transmits across 2 descriptors.
    let tx_a_p0 = RAM_BASE + 0x1_0000;
    let tx_a_p1 = RAM_BASE + 0x1_0100;
    let tx_a_p2 = RAM_BASE + 0x1_0200;
    mem.write(GuestAddress(tx_a_p0), b"alpha-").expect("a0");
    mem.write(GuestAddress(tx_a_p1), b"spans-three-")
        .expect("a1");
    mem.write(GuestAddress(tx_a_p2), b"descriptors!")
        .expect("a2");
    tx_a.submit_chain(
        &mem,
        0,
        &[
            (tx_a_p0, 6, false),
            (tx_a_p1, 12, false),
            (tx_a_p2, 12, false),
        ],
    );

    let tx_b_p0 = RAM_BASE + 0x1_1000;
    let tx_b_p1 = RAM_BASE + 0x1_1100;
    mem.write(GuestAddress(tx_b_p0), b"beta-channel:")
        .expect("b0");
    mem.write(GuestAddress(tx_b_p1), b"isolated-stream")
        .expect("b1");
    tx_b.submit_chain(&mem, 0, &[(tx_b_p0, 13, false), (tx_b_p1, 15, false)]);

    mmio_write_u32(&mut ta, REG_QUEUE_NOTIFY, TX_QUEUE as u32, &mem, &irq_a);
    mmio_write_u32(&mut tb, REG_QUEUE_NOTIFY, TX_QUEUE as u32, &mem, &irq_b);
    assert_eq!(tx_a.pop_used(&mem), Some((0, 0)));
    assert_eq!(tx_b.pop_used(&mem), Some((0, 0)));
    assert_eq!(irq_a.used_count(), 1);
    assert_eq!(irq_b.used_count(), 1);

    let mut out_a = [0u8; 64];
    let na = handle_a.read_output(&mut out_a);
    assert_eq!(&out_a[..na], b"alpha-spans-three-descriptors!");
    assert_eq!(handle_a.read_output(&mut out_a), 0);

    let mut out_b = [0u8; 64];
    let nb = handle_b.read_output(&mut out_b);
    assert_eq!(&out_b[..nb], b"beta-channel:isolated-stream");
    assert_eq!(handle_b.read_output(&mut out_b), 0);

    // Guest A offers an RX chain smaller than `prequeued_a` (16 bytes), then another chain (two
    // descriptors of 16 bytes each) to receive the rest.
    let rx_a_b0 = RAM_BASE + 0x1_2000;
    let rx_a_b1 = RAM_BASE + 0x1_2100;
    let rx_a_b2 = RAM_BASE + 0x1_2200;
    rx_a.submit_chain(&mem, 0, &[(rx_a_b0, 16, true)]);
    mmio_write_u32(&mut ta, REG_QUEUE_NOTIFY, RX_QUEUE as u32, &mem, &irq_a);
    assert_eq!(rx_a.pop_used(&mem), Some((0, 16)));
    let mut got_a = vec![0u8; 16];
    mem.read(GuestAddress(rx_a_b0), &mut got_a).expect("rx a0");

    rx_a.submit_chain(&mem, 1, &[(rx_a_b1, 16, true), (rx_a_b2, 32, true)]);
    mmio_write_u32(&mut ta, REG_QUEUE_NOTIFY, RX_QUEUE as u32, &mem, &irq_a);
    let rem_len = (prequeued_a.len() - 16) as u32;
    assert_eq!(rx_a.pop_used(&mem), Some((1, rem_len)));
    let mut part1 = [0u8; 16];
    let mut part2 = vec![0u8; (rem_len as usize) - 16];
    mem.read(GuestAddress(rx_a_b1), &mut part1).expect("rx a1");
    mem.read(GuestAddress(rx_a_b2), &mut part2).expect("rx a2");
    got_a.extend_from_slice(&part1);
    got_a.extend_from_slice(&part2);
    assert_eq!(got_a.as_slice(), prequeued_a);

    // Guest B offers an RX chain BEFORE host B writes input, then host B writes more bytes than
    // fit in that chain and calls host_event.
    let rx_b_b0 = RAM_BASE + 0x1_3000;
    let rx_b_b1 = RAM_BASE + 0x1_3100;
    rx_b.submit_chain(&mem, 0, &[(rx_b_b0, 10, true)]);
    mmio_write_u32(&mut tb, REG_QUEUE_NOTIFY, RX_QUEUE as u32, &mem, &irq_b);
    // No input yet -> chain not consumed.
    assert_eq!(rx_b.pop_used(&mem), None);

    let input_b = b"host-to-guest-B-exceeds-first-chain";
    assert_eq!(handle_b.write_input(input_b), input_b.len());
    tb.host_event(&mem, &irq_b);
    assert_eq!(rx_b.pop_used(&mem), Some((0, 10)));
    // Device A did not see any of device B's input.
    assert_eq!(handle_a.input_len(), 0);
    assert_eq!(rx_a.pop_used(&mem), None);

    // Offer second chain on B to receive remaining bytes.
    rx_b.submit_chain(&mem, 1, &[(rx_b_b1, 64, true)]);
    mmio_write_u32(&mut tb, REG_QUEUE_NOTIFY, RX_QUEUE as u32, &mem, &irq_b);
    assert_eq!(rx_b.pop_used(&mem), Some((1, (input_b.len() - 10) as u32)));

    let mut got_b = vec![0u8; input_b.len()];
    mem.read(GuestAddress(rx_b_b0), &mut got_b[..10])
        .expect("rx b0");
    mem.read(GuestAddress(rx_b_b1), &mut got_b[10..])
        .expect("rx b1");
    assert_eq!(got_b.as_slice(), input_b);
}

/// Reads, writes and flushes against a backing file return the file's bytes and persist the
/// guest's, including a request that spans several descriptors.
#[test]
fn block_device_reads_writes_and_flushes_a_backing_file() {
    let tmp = temp_dir("blk-rw");
    let disk_path = tmp.path().join("disk.bin");
    const SECTORS: u64 = 16;
    const DISK_LEN: usize = (SECTORS * 512) as usize;

    let initial: Vec<u8> = (0..DISK_LEN)
        .map(|i| {
            ((i / 512) as u8)
                .wrapping_mul(13)
                .wrapping_add((i & 0xff) as u8)
        })
        .collect();
    {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&disk_path)
            .expect("create backing file");
        f.write_all(&initial).expect("seed backing file");
        f.sync_all().expect("sync seed");
    }

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&disk_path)
        .expect("open backing file");
    let backend = FileBlockBackend::new(file).expect("FileBlockBackend::new");
    let blk = Block::new(backend, false, 32).expect("Block::new");
    let mut t = MmioTransport::new(Box::new(blk)).expect("MmioTransport::new");
    let mem = make_guest_memory(RAM_SIZE);
    let irq = TestIrq::new();

    // Check device ID, features, and config space.
    assert_eq!(mmio_read_u32(&mut t, REG_DEVICE_ID), VIRTIO_ID_BLOCK);
    mmio_write_u32(&mut t, REG_DEVICE_FEATURES_SEL, 0, &mem, &irq);
    assert_eq!(
        mmio_read_u32(&mut t, REG_DEVICE_FEATURES),
        (VIRTIO_BLK_F_SEG_MAX | VIRTIO_BLK_F_FLUSH) as u32
    );
    let mut cfg = [0xffu8; 32];
    t.read(REG_CONFIG, &mut cfg);
    assert_eq!(
        u64::from_le_bytes(cfg[0..8].try_into().expect("cap")),
        SECTORS
    );
    assert_eq!(u32::from_le_bytes(cfg[8..12].try_into().expect("smax")), 0);
    assert_eq!(
        u32::from_le_bytes(cfg[12..16].try_into().expect("seg_max")),
        30
    );
    assert!(cfg[16..].iter().all(|&b| b == 0));

    let mut q = DriverQueue::new(QueueLayout {
        size: 32,
        desc: RAM_BASE + 0x1000,
        avail: RAM_BASE + 0x2000,
        used: RAM_BASE + 0x3000,
    });
    q.reset(&mem);
    bring_up_device(
        &mut t,
        &mem,
        &irq,
        VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_SEG_MAX | VIRTIO_BLK_F_FLUSH,
        &[QueueLayout {
            size: q.layout.size,
            desc: q.layout.desc,
            avail: q.layout.avail,
            used: q.layout.used,
        }],
    );

    let hdr_addr = RAM_BASE + 0x1_0000;
    let buf_addr = RAM_BASE + 0x1_1000;
    let status_addr = RAM_BASE + 0x1_4000;

    // 1. Read sector 2 (512 bytes) and check returned data + used length.
    mem.write(GuestAddress(hdr_addr), &encode_blk_hdr(VIRTIO_BLK_T_IN, 2))
        .expect("hdr");
    mem.write(GuestAddress(status_addr), &[0xff]).expect("st");
    q.submit_chain(
        &mem,
        0,
        &[
            (hdr_addr, 16, false),
            (buf_addr, 512, true),
            (status_addr, 1, true),
        ],
    );
    mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
    assert_eq!(q.pop_used(&mem), Some((0, 513)));
    let mut st = [0u8; 1];
    mem.read(GuestAddress(status_addr), &mut st).expect("st");
    assert_eq!(st[0], VIRTIO_BLK_S_OK);
    let mut read_sec = [0u8; 512];
    mem.read(GuestAddress(buf_addr), &mut read_sec)
        .expect("read sec");
    assert_eq!(read_sec.as_slice(), &initial[1024..1536]);

    // 2. Write 2 sectors (1024 bytes) at sector 4 spanning 3 non-contiguous descriptors, then flush.
    let write_payload: Vec<u8> = (0..1024)
        .map(|i| 0xa0u8.wrapping_add((i % 97) as u8))
        .collect();
    let w0 = RAM_BASE + 0x1_5000;
    let w1 = RAM_BASE + 0x1_6000;
    let w2 = RAM_BASE + 0x1_7000;
    mem.write(GuestAddress(w0), &write_payload[..100])
        .expect("w0");
    mem.write(GuestAddress(w1), &write_payload[100..400])
        .expect("w1");
    mem.write(GuestAddress(w2), &write_payload[400..1024])
        .expect("w2");
    mem.write(GuestAddress(hdr_addr), &encode_blk_hdr(VIRTIO_BLK_T_OUT, 4))
        .expect("hdr");
    mem.write(GuestAddress(status_addr), &[0xff]).expect("st");
    q.submit_chain(
        &mem,
        0,
        &[
            (hdr_addr, 16, false),
            (w0, 100, false),
            (w1, 300, false),
            (w2, 624, false),
            (status_addr, 1, true),
        ],
    );
    mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
    assert_eq!(q.pop_used(&mem), Some((0, 1)));
    mem.read(GuestAddress(status_addr), &mut st).expect("st");
    assert_eq!(st[0], VIRTIO_BLK_S_OK);

    // Flush.
    mem.write(
        GuestAddress(hdr_addr),
        &encode_blk_hdr(VIRTIO_BLK_T_FLUSH, 0),
    )
    .expect("flush hdr");
    mem.write(GuestAddress(status_addr), &[0xff]).expect("st");
    q.submit_chain(&mem, 0, &[(hdr_addr, 16, false), (status_addr, 1, true)]);
    mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
    assert_eq!(q.pop_used(&mem), Some((0, 1)));
    mem.read(GuestAddress(status_addr), &mut st).expect("st");
    assert_eq!(st[0], VIRTIO_BLK_S_OK);

    // Reopen backing file from disk and verify persisted bytes.
    let persisted = fs::read(&disk_path).expect("reopen backing file");
    assert_eq!(persisted.len(), DISK_LEN);
    assert_eq!(&persisted[..4 * 512], &initial[..4 * 512]);
    assert_eq!(&persisted[4 * 512..6 * 512], write_payload.as_slice());
    assert_eq!(&persisted[6 * 512..], &initial[6 * 512..]);

    // 3. Read back sectors 4..6 with the 16-byte header split across 2 descriptors (7 + 9) and
    // writable data + trailing status byte sharing the final descriptor.
    let split_hdr = encode_blk_hdr(VIRTIO_BLK_T_IN, 4);
    let h0 = RAM_BASE + 0x1_8000;
    let h1 = RAM_BASE + 0x1_8100;
    let r0 = RAM_BASE + 0x1_9000;
    let r1 = RAM_BASE + 0x1_a000;
    mem.write(GuestAddress(h0), &split_hdr[..7]).expect("h0");
    mem.write(GuestAddress(h1), &split_hdr[7..]).expect("h1");
    mem.write(GuestAddress(r0), &[0u8; 600]).expect("zero r0");
    mem.write(GuestAddress(r1), &[0xffu8; 425])
        .expect("fill r1");
    q.submit_chain(
        &mem,
        0,
        &[
            (h0, 7, false),
            (h1, 9, false),
            (r0, 600, true),
            (r1, 425, true), // 424 bytes data + 1 trailing status byte
        ],
    );
    mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
    assert_eq!(q.pop_used(&mem), Some((0, 1025)));
    let mut got = [0u8; 1025];
    mem.read(GuestAddress(r0), &mut got[..600]).expect("r0");
    mem.read(GuestAddress(r1), &mut got[600..]).expect("r1");
    assert_eq!(&got[..1024], write_payload.as_slice());
    assert_eq!(got[1024], VIRTIO_BLK_S_OK);

    // 4. VIRTIO_BLK_T_GET_ID returns fixed 20-byte zero-padded identifier and used_len == 21.
    let id_addr = RAM_BASE + 0x1_b000;
    mem.write(
        GuestAddress(hdr_addr),
        &encode_blk_hdr(VIRTIO_BLK_T_GET_ID, 0),
    )
    .expect("id hdr");
    mem.write(GuestAddress(id_addr), &[0xee; VIRTIO_BLK_ID_BYTES])
        .expect("fill id");
    mem.write(GuestAddress(status_addr), &[0xff]).expect("st");
    q.submit_chain(
        &mem,
        0,
        &[
            (hdr_addr, 16, false),
            (id_addr, VIRTIO_BLK_ID_BYTES as u32, true),
            (status_addr, 1, true),
        ],
    );
    mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
    assert_eq!(
        q.pop_used(&mem),
        Some((0, (VIRTIO_BLK_ID_BYTES + 1) as u32))
    );
    let mut got_id = [0u8; VIRTIO_BLK_ID_BYTES];
    mem.read(GuestAddress(id_addr), &mut got_id).expect("id");
    assert_eq!(got_id, BLOCK_DEVICE_ID);
    mem.read(GuestAddress(status_addr), &mut st).expect("st");
    assert_eq!(st[0], VIRTIO_BLK_S_OK);
}

/// A request past the end of the disk, or a write to a read-only disk, completes with an error
/// status and changes nothing.
#[test]
fn block_device_refuses_requests_outside_the_disk_or_against_read_only() {
    let tmp = temp_dir("blk-bounds");
    let disk_path = tmp.path().join("disk.bin");
    const SCRATCH_SECTORS: u64 = (block::SCRATCH_SIZE as u64) / 512;
    const SECTORS: u64 = SCRATCH_SECTORS + 8;
    const DISK_LEN: usize = (SECTORS * 512) as usize;
    let initial: Vec<u8> = (0..DISK_LEN).map(|i| ((i * 31) ^ 0x5c) as u8).collect();
    fs::write(&disk_path, &initial).expect("seed disk");

    let mem = make_guest_memory(RAM_SIZE);
    let irq = TestIrq::new();

    let hdr_addr = RAM_BASE + 0x1_0000;
    let data_addr = RAM_BASE + 0x1_1000;
    let status_addr = RAM_BASE + 0x1_3000;
    let large_data_addr = RAM_BASE + 0x2_0000;
    let large_write_len = (block::SCRATCH_SIZE + 512) as u32;
    mem.write(GuestAddress(data_addr), &[0x77u8; 2048])
        .expect("seed guest data");
    mem.write(
        GuestAddress(large_data_addr),
        &vec![0x77u8; large_write_len as usize],
    )
    .expect("seed large guest data");

    // Helper: verify disk file is untouched and a valid read of sector 0 still succeeds.
    let verify_intact_and_alive =
        |t: &mut MmioTransport, q: &mut DriverQueue, mem: &GuestMemory, irq: &TestIrq| {
            assert_eq!(
                fs::read(&disk_path).expect("read disk"),
                initial,
                "disk contents changed on refused request"
            );
            mem.write(GuestAddress(hdr_addr), &encode_blk_hdr(VIRTIO_BLK_T_IN, 0))
                .expect("valid read hdr");
            mem.write(GuestAddress(status_addr), &[0xff]).expect("st");
            let read_buf = RAM_BASE + 0x1_4000;
            mem.write(GuestAddress(read_buf), &[0u8; 512]).expect("clr");
            q.submit_chain(
                mem,
                0,
                &[
                    (hdr_addr, 16, false),
                    (read_buf, 512, true),
                    (status_addr, 1, true),
                ],
            );
            mmio_write_u32(t, REG_QUEUE_NOTIFY, 0, mem, irq);
            assert_eq!(q.pop_used(mem), Some((0, 513)));
            let mut st = [0u8; 1];
            mem.read(GuestAddress(status_addr), &mut st).expect("st");
            assert_eq!(st[0], VIRTIO_BLK_S_OK);
            let mut got = [0u8; 512];
            mem.read(GuestAddress(read_buf), &mut got).expect("got");
            assert_eq!(got.as_slice(), &initial[..512]);
        };

    // Part 1: Read-write disk boundary, overflow, alignment, and unknown type checks.
    {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&disk_path)
            .expect("open rw");
        let blk = Block::new(FileBlockBackend::new(file).expect("backend"), false, 16)
            .expect("Block::new");
        let mut t = MmioTransport::new(Box::new(blk)).expect("MmioTransport::new");
        let mut q = DriverQueue::new(QueueLayout {
            size: 16,
            desc: RAM_BASE + 0x1000,
            avail: RAM_BASE + 0x2000,
            used: RAM_BASE + 0x3000,
        });
        q.reset(&mem);
        bring_up_device(
            &mut t,
            &mem,
            &irq,
            VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_SEG_MAX | VIRTIO_BLK_F_FLUSH,
            &[QueueLayout {
                size: q.layout.size,
                desc: q.layout.desc,
                avail: q.layout.avail,
                used: q.layout.used,
            }],
        );

        let bad_cases: &[(&str, u32, u64, u32, bool, u8)] = &[
            (
                "read last sector + 1",
                VIRTIO_BLK_T_IN,
                SECTORS,
                512,
                true,
                VIRTIO_BLK_S_IOERR,
            ),
            (
                "write straddling end",
                VIRTIO_BLK_T_OUT,
                SECTORS - 1,
                1024,
                false,
                VIRTIO_BLK_S_IOERR,
            ),
            (
                "sector * 512 overflow",
                VIRTIO_BLK_T_OUT,
                (u64::MAX / 512) + 1,
                512,
                false,
                VIRTIO_BLK_S_IOERR,
            ),
            (
                "sector * 512 + len overflow",
                VIRTIO_BLK_T_IN,
                u64::MAX / 512,
                512,
                true,
                VIRTIO_BLK_S_IOERR,
            ),
            (
                "read non-multiple of 512",
                VIRTIO_BLK_T_IN,
                0,
                500,
                true,
                VIRTIO_BLK_S_IOERR,
            ),
            (
                "write non-multiple of 512",
                VIRTIO_BLK_T_OUT,
                0,
                513,
                false,
                VIRTIO_BLK_S_IOERR,
            ),
            (
                "unknown request type",
                0x99,
                0,
                512,
                false,
                VIRTIO_BLK_S_UNSUPP,
            ),
        ];

        for &(label, req_type, sector, data_len, data_writable, expected_status) in bad_cases {
            mem.write(GuestAddress(hdr_addr), &encode_blk_hdr(req_type, sector))
                .expect("hdr");
            mem.write(GuestAddress(status_addr), &[0xff]).expect("st");
            q.submit_chain(
                &mem,
                0,
                &[
                    (hdr_addr, 16, false),
                    (data_addr, data_len, data_writable),
                    (status_addr, 1, true),
                ],
            );
            mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
            assert_eq!(q.pop_used(&mem), Some((0, 1)), "{label}: used len");
            let mut st = [0u8; 1];
            mem.read(GuestAddress(status_addr), &mut st).expect("st");
            assert_eq!(st[0], expected_status, "{label}: status");
            verify_intact_and_alive(&mut t, &mut q, &mem, &irq);
        }

        // Write larger than block::SCRATCH_SIZE whose first full chunk lies inside the disk
        // while its tail straddles the end: whole-range validation must stop every byte.
        mem.write(
            GuestAddress(hdr_addr),
            &encode_blk_hdr(VIRTIO_BLK_T_OUT, SECTORS - SCRATCH_SECTORS),
        )
        .expect("large straddling hdr");
        mem.write(GuestAddress(status_addr), &[0xff]).expect("st");
        q.submit_chain(
            &mem,
            0,
            &[
                (hdr_addr, 16, false),
                (large_data_addr, large_write_len, false),
                (status_addr, 1, true),
            ],
        );
        mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
        assert_eq!(q.pop_used(&mem), Some((0, 1)));
        let mut st = [0u8; 1];
        mem.read(GuestAddress(status_addr), &mut st).expect("st");
        assert_eq!(st[0], VIRTIO_BLK_S_IOERR);
        verify_intact_and_alive(&mut t, &mut q, &mem, &irq);
    }

    // Part 2: Read-only disk refuses writes, omits FLUSH, completes RO flush as OK, and recovers via reset.
    {
        let file = OpenOptions::new()
            .read(true)
            .open(&disk_path)
            .expect("open ro");
        let blk = Block::new(FileBlockBackend::new(file).expect("backend"), true, 16)
            .expect("Block::new ro");
        let mut t = MmioTransport::new(Box::new(blk)).expect("MmioTransport::new");

        mmio_write_u32(&mut t, REG_DEVICE_FEATURES_SEL, 0, &mem, &irq);
        let ro_offered = mmio_read_u32(&mut t, REG_DEVICE_FEATURES);
        assert_ne!(ro_offered & (VIRTIO_BLK_F_RO as u32), 0);
        assert_eq!(ro_offered & (VIRTIO_BLK_F_FLUSH as u32), 0);

        let mut q = DriverQueue::new(QueueLayout {
            size: 16,
            desc: RAM_BASE + 0x1000,
            avail: RAM_BASE + 0x2000,
            used: RAM_BASE + 0x3000,
        });
        let ro_features = VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_SEG_MAX | VIRTIO_BLK_F_RO;
        q.reset(&mem);
        bring_up_device(
            &mut t,
            &mem,
            &irq,
            ro_features,
            &[QueueLayout {
                size: q.layout.size,
                desc: q.layout.desc,
                avail: q.layout.avail,
                used: q.layout.used,
            }],
        );

        // Write on read-only disk -> VIRTIO_BLK_S_IOERR.
        mem.write(GuestAddress(hdr_addr), &encode_blk_hdr(VIRTIO_BLK_T_OUT, 0))
            .expect("hdr");
        mem.write(GuestAddress(status_addr), &[0xff]).expect("st");
        q.submit_chain(
            &mem,
            0,
            &[
                (hdr_addr, 16, false),
                (data_addr, 512, false),
                (status_addr, 1, true),
            ],
        );
        mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
        assert_eq!(q.pop_used(&mem), Some((0, 1)));
        let mut st = [0u8; 1];
        mem.read(GuestAddress(status_addr), &mut st).expect("st");
        assert_eq!(st[0], VIRTIO_BLK_S_IOERR);
        verify_intact_and_alive(&mut t, &mut q, &mem, &irq);

        // Flush on read-only disk -> VIRTIO_BLK_S_OK without touching the backend.
        mem.write(
            GuestAddress(hdr_addr),
            &encode_blk_hdr(VIRTIO_BLK_T_FLUSH, 0),
        )
        .expect("hdr");
        mem.write(GuestAddress(status_addr), &[0xff]).expect("st");
        q.submit_chain(&mem, 0, &[(hdr_addr, 16, false), (status_addr, 1, true)]);
        mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
        assert_eq!(q.pop_used(&mem), Some((0, 1)));
        mem.read(GuestAddress(status_addr), &mut st).expect("st");
        assert_eq!(st[0], VIRTIO_BLK_S_OK);
        verify_intact_and_alive(&mut t, &mut q, &mem, &irq);

        // Flush with data on read-only disk -> VIRTIO_BLK_S_IOERR.
        mem.write(
            GuestAddress(hdr_addr),
            &encode_blk_hdr(VIRTIO_BLK_T_FLUSH, 0),
        )
        .expect("hdr");
        mem.write(GuestAddress(status_addr), &[0xff]).expect("st");
        q.submit_chain(
            &mem,
            0,
            &[
                (hdr_addr, 16, false),
                (data_addr, 512, false),
                (status_addr, 1, true),
            ],
        );
        mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
        assert_eq!(q.pop_used(&mem), Some((0, 1)));
        mem.read(GuestAddress(status_addr), &mut st).expect("st");
        assert_eq!(st[0], VIRTIO_BLK_S_IOERR);
        verify_intact_and_alive(&mut t, &mut q, &mem, &irq);

        // Chain with no writable byte -> DEVICE_NEEDS_RESET; reset restores service.
        let cfg_before = irq.config_count();
        mem.write(GuestAddress(hdr_addr), &encode_blk_hdr(VIRTIO_BLK_T_IN, 0))
            .expect("hdr");
        q.submit_chain(&mem, 0, &[(hdr_addr, 16, false)]);
        mmio_write_u32(&mut t, REG_QUEUE_NOTIFY, 0, &mem, &irq);
        assert!(!t.is_active());
        assert_ne!(t.status() & STATUS_DEVICE_NEEDS_RESET, 0);
        assert_ne!(t.interrupt_status() & INTERRUPT_CONFIG, 0);
        assert_eq!(irq.config_count(), cfg_before + 1);

        // Reset and bring up again; valid reads work.
        q.reset(&mem);
        bring_up_device(
            &mut t,
            &mem,
            &irq,
            ro_features,
            &[QueueLayout {
                size: q.layout.size,
                desc: q.layout.desc,
                avail: q.layout.avail,
                used: q.layout.used,
            }],
        );
        assert!(t.is_active());
        verify_intact_and_alive(&mut t, &mut q, &mem, &irq);
    }
}
