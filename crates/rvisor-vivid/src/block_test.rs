use super::*;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_core::Host;
use rvisor_kernel_platform::{BackingRegistry, EventFd, GuestRam, LinuxHost};

use crate::mmio::{
    MmioTransport, REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL, REG_QUEUE_DESC_HIGH,
    REG_QUEUE_DESC_LOW, REG_QUEUE_DEVICE_HIGH, REG_QUEUE_DEVICE_LOW, REG_QUEUE_DRIVER_HIGH,
    REG_QUEUE_DRIVER_LOW, REG_QUEUE_NOTIFY, REG_QUEUE_NUM, REG_QUEUE_READY, REG_QUEUE_SEL,
    REG_STATUS, STATUS_ACKNOWLEDGE, STATUS_DRIVER, STATUS_DRIVER_OK, STATUS_FEATURES_OK,
};
use crate::queue::{VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE};

const RAM_BASE: u64 = 0x2000_0000;
const RAM_SIZE: usize = 64 * 1024;

struct MemBackend {
    data: Mutex<Vec<u8>>,
    fail_read: bool,
    fail_write: bool,
    fail_flush: bool,
    flush_calls: Arc<AtomicUsize>,
}

impl MemBackend {
    fn new(bytes: Vec<u8>) -> Self {
        Self {
            data: Mutex::new(bytes),
            fail_read: false,
            fail_write: false,
            fail_flush: false,
            flush_calls: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl BlockBackend for MemBackend {
    fn len(&self) -> u64 {
        self.data.lock().expect("lock").len() as u64
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        if self.fail_read {
            return Err(io::Error::other("injected read error"));
        }
        let data = self.data.lock().expect("lock");
        let off = offset as usize;
        buf.copy_from_slice(&data[off..off + buf.len()]);
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        if self.fail_write {
            return Err(io::Error::other("injected write error"));
        }
        let mut data = self.data.lock().expect("lock");
        let off = offset as usize;
        data[off..off + buf.len()].copy_from_slice(buf);
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        self.flush_calls.fetch_add(1, Ordering::AcqRel);
        if self.fail_flush {
            return Err(io::Error::other("injected flush error"));
        }
        Ok(())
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

#[test]
fn block_new_validates_length_and_queue_size_and_exposes_config() {
    assert!(Block::new(MemBackend::new(vec![0u8; 511]), false, 16).is_err());
    assert!(Block::new(MemBackend::new(vec![0u8; 513]), false, 16).is_err());
    for bad_q in [0u16, 1, 2, 3, 6, 32_769] {
        assert_eq!(
            Block::new(MemBackend::new(vec![0u8; 1024]), false, bad_q).err(),
            Some(Error::InvalidQueueSize(u32::from(bad_q)))
        );
    }

    let mut blk = Block::new(MemBackend::new(vec![0u8; 10 * 512]), true, 64).expect("block");
    assert_eq!(blk.device_type(), VIRTIO_ID_BLOCK);
    assert_eq!(blk.features(), VIRTIO_BLK_F_SEG_MAX | VIRTIO_BLK_F_RO);
    assert_eq!(blk.queue_max_sizes(), &[64]);

    let rw_blk = Block::new(MemBackend::new(vec![0u8; 10 * 512]), false, 64).expect("rw");
    assert_eq!(rw_blk.features(), VIRTIO_BLK_F_SEG_MAX | VIRTIO_BLK_F_FLUSH);

    let mut cfg = [0xffu8; 128];
    blk.read_config(0, &mut cfg);
    assert_eq!(u64::from_le_bytes(cfg[0..8].try_into().expect("cap")), 10);
    assert_eq!(
        u32::from_le_bytes(cfg[8..12].try_into().expect("size_max")),
        0
    );
    assert_eq!(
        u32::from_le_bytes(cfg[12..16].try_into().expect("seg_max")),
        62
    );
    assert!(cfg[16..].iter().all(|&b| b == 0));

    // Writes to config space are ignored.
    blk.write_config(0, &[0xaa; 16]);
    let mut cap = [0u8; 8];
    blk.read_config(0, &mut cap);
    assert_eq!(u64::from_le_bytes(cap), 10);

    // Overflowing config offset reads as zeros.
    let mut far = [0xeeu8; 4];
    blk.read_config(u64::MAX - 1, &mut far);
    assert_eq!(far, [0u8; 4]);
}

#[test]
fn read_stream_handles_header_split_in_every_position() {
    let mem = make_mem();
    let mut expected = [0u8; 16];
    for (i, b) in expected.iter_mut().enumerate() {
        *b = 0x10 + i as u8;
    }

    // Every 2-way split from 1+15 through 15+1 across non-contiguous guest buffers.
    for split in 1usize..16 {
        let addr_a = RAM_BASE + 0x1000;
        let addr_b = RAM_BASE + 0x2000;
        mem.write(GuestAddress(addr_a), &expected[..split])
            .expect("write a");
        mem.write(GuestAddress(addr_b), &expected[split..])
            .expect("write b");

        let bufs = [
            Buffer {
                addr: GuestAddress(addr_a),
                len: split as u32,
            },
            Buffer {
                addr: GuestAddress(addr_b),
                len: (16 - split) as u32,
            },
        ];
        let mut stream = ReadStream::new(&bufs).expect("stream");
        assert_eq!(stream.remaining(), 16);
        let mut got = [0u8; 16];
        stream.read_exact(&mem, &mut got).expect("read_exact");
        assert_eq!(got, expected);
        assert_eq!(stream.remaining(), 0);
    }

    // 16 separate 1-byte descriptors spaced apart.
    let mut byte_bufs = Vec::new();
    for (i, &b) in expected.iter().enumerate() {
        let addr = RAM_BASE + 0x3000 + (i as u64) * 32;
        mem.write(GuestAddress(addr), &[b]).expect("write byte");
        byte_bufs.push(Buffer {
            addr: GuestAddress(addr),
            len: 1,
        });
    }
    let mut stream = ReadStream::new(&byte_bufs).expect("stream");
    let mut got = [0u8; 16];
    stream.read_exact(&mem, &mut got).expect("read 16x1");
    assert_eq!(got, expected);

    // Header + payload combined inside one descriptor.
    let combined_addr = RAM_BASE + 0x4000;
    let mut combined = Vec::from(expected);
    combined.extend_from_slice(b"payload-bytes");
    mem.write(GuestAddress(combined_addr), &combined)
        .expect("combined");
    let single = [Buffer {
        addr: GuestAddress(combined_addr),
        len: combined.len() as u32,
    }];
    let mut stream = ReadStream::new(&single).expect("single");
    let mut got_hdr = [0u8; 16];
    let mut got_pay = [0u8; 13];
    stream.read_exact(&mem, &mut got_hdr).expect("hdr");
    stream.read_exact(&mem, &mut got_pay).expect("pay");
    assert_eq!(got_hdr, expected);
    assert_eq!(&got_pay, b"payload-bytes");
    assert_eq!(stream.remaining(), 0);
    assert!(stream.read_exact(&mem, &mut [0u8; 1]).is_err());
}

#[test]
fn write_stream_places_data_and_status_in_every_split_position() {
    let mem = make_mem();
    let data: Vec<u8> = (0u8..32)
        .map(|i| i.wrapping_mul(7).wrapping_add(3))
        .collect();

    // Single buffer containing all data + 1 trailing status byte.
    {
        let addr = RAM_BASE + 0x1000;
        mem.write(GuestAddress(addr), &[0u8; 33]).expect("zero");
        let bufs = [Buffer {
            addr: GuestAddress(addr),
            len: 33,
        }];
        let mut ws = WriteStream::new(&bufs).expect("ws");
        assert_eq!(ws.data_remaining(), 32);
        // Writing 33 bytes into data stream must fail so status byte is protected.
        assert!(ws.write_all(&mem, &[0u8; 33]).is_err());
        ws.write_all(&mem, &data).expect("write data");
        ws.write_status(&mem, 0x5a).expect("write status");

        let mut out = [0u8; 33];
        mem.read(GuestAddress(addr), &mut out).expect("read");
        assert_eq!(&out[..32], data.as_slice());
        assert_eq!(out[32], 0x5a);
    }

    // Every 2-way split of the 33 total writable bytes (1+32 through 32+1).
    for split in 1usize..33 {
        let addr_a = RAM_BASE + 0x2000;
        let addr_b = RAM_BASE + 0x3000;
        mem.write(GuestAddress(addr_a), &[0u8; 64]).expect("zero a");
        mem.write(GuestAddress(addr_b), &[0u8; 64]).expect("zero b");
        let bufs = [
            Buffer {
                addr: GuestAddress(addr_a),
                len: split as u32,
            },
            Buffer {
                addr: GuestAddress(addr_b),
                len: (33 - split) as u32,
            },
        ];
        let mut ws = WriteStream::new(&bufs).expect("ws");
        assert_eq!(ws.data_remaining(), 32);
        ws.write_all(&mem, &data).expect("write data");
        ws.write_status(&mem, VIRTIO_BLK_S_OK).expect("status");

        let mut combined = [0u8; 33];
        mem.read(GuestAddress(addr_a), &mut combined[..split])
            .expect("read a");
        mem.read(GuestAddress(addr_b), &mut combined[split..])
            .expect("read b");
        assert_eq!(&combined[..32], data.as_slice());
        assert_eq!(combined[32], VIRTIO_BLK_S_OK);
    }

    // Empty writable slice is rejected.
    assert!(WriteStream::new(&[]).is_err());
}

#[test]
fn handle_request_splits_header_and_handles_backend_errors() {
    let mem = make_mem();
    let disk_data: Vec<u8> = (0..1024).map(|i| (i % 251) as u8).collect();
    let mut scratch = vec![0u8; SCRATCH_SIZE];

    // Header split 5+11 and writable split 300+213 (status at end of second buffer).
    let backend = MemBackend::new(disk_data.clone());
    let mut hdr = [0u8; 16];
    hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_IN.to_le_bytes());
    hdr[8..16].copy_from_slice(&1u64.to_le_bytes()); // sector 1
    mem.write(GuestAddress(RAM_BASE + 0x100), &hdr[..5])
        .expect("h1");
    mem.write(GuestAddress(RAM_BASE + 0x200), &hdr[5..])
        .expect("h2");
    let chain = DescriptorChain {
        head: 0,
        readable: vec![
            Buffer {
                addr: GuestAddress(RAM_BASE + 0x100),
                len: 5,
            },
            Buffer {
                addr: GuestAddress(RAM_BASE + 0x200),
                len: 11,
            },
        ],
        writable: vec![
            Buffer {
                addr: GuestAddress(RAM_BASE + 0x1000),
                len: 300,
            },
            Buffer {
                addr: GuestAddress(RAM_BASE + 0x2000),
                len: 213,
            },
        ],
    };
    let (used, io_bytes) =
        handle_request(&backend, 1024, false, &chain, &mem, &mut scratch).expect("handle_request");
    assert_eq!(used, 513);
    assert_eq!(io_bytes, 512);
    let mut out = [0u8; 513];
    mem.read(GuestAddress(RAM_BASE + 0x1000), &mut out[..300])
        .expect("r1");
    mem.read(GuestAddress(RAM_BASE + 0x2000), &mut out[300..])
        .expect("r2");
    assert_eq!(&out[..512], &disk_data[512..1024]);
    assert_eq!(out[512], VIRTIO_BLK_S_OK);

    // Backend read error completes with VIRTIO_BLK_S_IOERR and used_len == 1.
    let mut err_backend = MemBackend::new(disk_data.clone());
    err_backend.fail_read = true;
    let (used, _) =
        handle_request(&err_backend, 1024, false, &chain, &mem, &mut scratch).expect("read ioerr");
    assert_eq!(used, 1);
    let mut st = [0u8; 1];
    mem.read(GuestAddress(RAM_BASE + 0x2000 + 212), &mut st)
        .expect("st");
    assert_eq!(st[0], VIRTIO_BLK_S_IOERR);

    // Backend write error and flush error complete with VIRTIO_BLK_S_IOERR.
    let mut err_backend = MemBackend::new(disk_data);
    err_backend.fail_write = true;
    err_backend.fail_flush = true;
    let mut out_hdr = [0u8; 16];
    out_hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_OUT.to_le_bytes());
    mem.write(GuestAddress(RAM_BASE + 0x3000), &out_hdr)
        .expect("out hdr");
    let write_chain = DescriptorChain {
        head: 0,
        readable: vec![
            Buffer {
                addr: GuestAddress(RAM_BASE + 0x3000),
                len: 16,
            },
            Buffer {
                addr: GuestAddress(RAM_BASE + 0x4000),
                len: 512,
            },
        ],
        writable: vec![Buffer {
            addr: GuestAddress(RAM_BASE + 0x5000),
            len: 1,
        }],
    };
    let (used, _) = handle_request(&err_backend, 1024, false, &write_chain, &mem, &mut scratch)
        .expect("write ioerr");
    assert_eq!(used, 1);
    mem.read(GuestAddress(RAM_BASE + 0x5000), &mut st)
        .expect("st");
    assert_eq!(st[0], VIRTIO_BLK_S_IOERR);

    let mut flush_hdr = [0u8; 16];
    flush_hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_FLUSH.to_le_bytes());
    mem.write(GuestAddress(RAM_BASE + 0x3000), &flush_hdr)
        .expect("flush hdr");
    let flush_chain = DescriptorChain {
        head: 0,
        readable: vec![Buffer {
            addr: GuestAddress(RAM_BASE + 0x3000),
            len: 16,
        }],
        writable: vec![Buffer {
            addr: GuestAddress(RAM_BASE + 0x5000),
            len: 1,
        }],
    };
    let (used, _) = handle_request(&err_backend, 1024, false, &flush_chain, &mem, &mut scratch)
        .expect("flush ioerr");
    assert_eq!(used, 1);
    mem.read(GuestAddress(RAM_BASE + 0x5000), &mut st)
        .expect("st");
    assert_eq!(st[0], VIRTIO_BLK_S_IOERR);

    // Fewer than 16 readable bytes is a device error.
    let short_chain = DescriptorChain {
        head: 0,
        readable: vec![Buffer {
            addr: GuestAddress(RAM_BASE + 0x3000),
            len: 15,
        }],
        writable: vec![Buffer {
            addr: GuestAddress(RAM_BASE + 0x5000),
            len: 1,
        }],
    };
    assert!(handle_request(&err_backend, 1024, false, &short_chain, &mem, &mut scratch).is_err());
}

#[test]
fn block_hostile_ring_aliasing_cannot_spin_queue_notify() {
    struct CountIrq {
        used: AtomicUsize,
        config: AtomicUsize,
    }
    impl Interrupt for CountIrq {
        fn signal_used_queue(&self) {
            self.used.fetch_add(1, Ordering::AcqRel);
        }
        fn signal_config_change(&self) {
            self.config.fetch_add(1, Ordering::AcqRel);
        }
    }

    struct AliasBackend {
        data: Vec<u8>,
        stop: Arc<AtomicBool>,
        reads: Arc<AtomicUsize>,
    }
    impl BlockBackend for AliasBackend {
        fn len(&self) -> u64 {
            self.data.len() as u64
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            if self.stop.load(Ordering::Acquire) {
                return Err(io::Error::other("aborted after deadline"));
            }
            self.reads.fetch_add(1, Ordering::AcqRel);
            let off = offset as usize;
            buf.copy_from_slice(&self.data[off..off + buf.len()]);
            Ok(())
        }
        fn write_at(&self, _offset: u64, _buf: &[u8]) -> io::Result<()> {
            Err(io::Error::other("read-only test backend"))
        }
        fn flush(&self) -> io::Result<()> {
            Ok(())
        }
    }

    struct ThreadGuard {
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }
    impl Drop for ThreadGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    const Q_SIZE: u16 = 256;
    const BATCH: u16 = MAX_REQUESTS_PER_NOTIFY as u16;
    const SECTORS: usize = 65_536 / (BATCH as usize);
    const DESC_ADDR: u64 = RAM_BASE + 0x1000;
    const AVAIL_ADDR: u64 = RAM_BASE + 0x2000;
    const USED_ADDR: u64 = RAM_BASE + 0x3000;
    const HDR_ADDR: u64 = RAM_BASE + 0x4000;
    const UNSUPP_HDR_ADDR: u64 = RAM_BASE + 0x4100;
    const UNSUPP_STATUS_ADDR: u64 = RAM_BASE + 0x4200;
    const SINK_ADDR: u64 = RAM_BASE + 0x5000;

    let mut disk = vec![0u8; SECTORS * (SECTOR_SIZE as usize)];
    for k in 0..SECTORS {
        let sec = &mut disk[k * 512..(k + 1) * 512];
        let next_avail_idx = ((k + 2) * usize::from(BATCH)) as u16;
        let next_sector = ((k + 1) % SECTORS) as u64;
        sec[0..2].copy_from_slice(&next_avail_idx.to_le_bytes());
        sec[2..6].copy_from_slice(&VIRTIO_BLK_T_IN.to_le_bytes());
        sec[10..18].copy_from_slice(&next_sector.to_le_bytes());
    }

    let mem = Arc::new(make_mem());
    let write_desc = |idx: u16, addr: u64, len: u32, flags: u16, next: u16| {
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&addr.to_le_bytes());
        raw[8..12].copy_from_slice(&len.to_le_bytes());
        raw[12..14].copy_from_slice(&flags.to_le_bytes());
        raw[14..16].copy_from_slice(&next.to_le_bytes());
        mem.write(GuestAddress(DESC_ADDR + u64::from(idx) * 16), &raw)
            .expect("write desc");
    };

    // Chain 0: IN read whose writable stream aliases avail.idx and its own 16-byte header.
    write_desc(0, HDR_ADDR, 16, VIRTQ_DESC_F_NEXT, 1);
    write_desc(
        1,
        AVAIL_ADDR + 2,
        2,
        VIRTQ_DESC_F_WRITE | VIRTQ_DESC_F_NEXT,
        2,
    );
    write_desc(2, HDR_ADDR, 16, VIRTQ_DESC_F_WRITE | VIRTQ_DESC_F_NEXT, 3);
    write_desc(3, SINK_ADDR, 495, VIRTQ_DESC_F_WRITE, 0);

    // Chain 4: fast UNSUPP request used for all non-aliasing slots.
    write_desc(4, UNSUPP_HDR_ADDR, 16, VIRTQ_DESC_F_NEXT, 5);
    write_desc(5, UNSUPP_STATUS_ADDR, 1, VIRTQ_DESC_F_WRITE, 0);

    let mut init_hdr = [0u8; 16];
    init_hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_IN.to_le_bytes());
    mem.write(GuestAddress(HDR_ADDR), &init_hdr).expect("hdr");
    let mut unsupp_hdr = [0u8; 16];
    unsupp_hdr[0..4].copy_from_slice(&0x99u32.to_le_bytes());
    mem.write(GuestAddress(UNSUPP_HDR_ADDR), &unsupp_hdr)
        .expect("unsupp hdr");

    for slot in 0..Q_SIZE {
        let head = if slot % BATCH == BATCH - 1 { 0 } else { 4 };
        mem.store_u16(
            GuestAddress(AVAIL_ADDR + 4 + u64::from(slot) * 2),
            head,
            Ordering::Relaxed,
        )
        .expect("avail ring");
    }
    mem.store_u16(GuestAddress(AVAIL_ADDR + 2), BATCH, Ordering::Release)
        .expect("avail idx");

    let stop = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));
    let (done_tx, done_rx) = mpsc::channel();

    let mem_worker = Arc::clone(&mem);
    let stop_worker = Arc::clone(&stop);
    let reads_worker = Arc::clone(&reads);
    let worker = thread::spawn(move || {
        let irq = CountIrq {
            used: AtomicUsize::new(0),
            config: AtomicUsize::new(0),
        };
        let backend = AliasBackend {
            data: disk,
            stop: stop_worker,
            reads: reads_worker,
        };
        let blk = Block::new(backend, true, Q_SIZE).expect("Block::new");
        let mut t = MmioTransport::new(Box::new(blk)).expect("MmioTransport::new");
        let write_u32 = |t: &mut MmioTransport, off: u64, v: u32| {
            t.write(off, &v.to_le_bytes(), &mem_worker, &irq);
        };
        write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE);
        write_u32(&mut t, REG_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
        write_u32(&mut t, REG_DRIVER_FEATURES_SEL, 1);
        write_u32(&mut t, REG_DRIVER_FEATURES, 1);
        write_u32(
            &mut t,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        );
        write_u32(&mut t, REG_QUEUE_SEL, 0);
        write_u32(&mut t, REG_QUEUE_NUM, u32::from(Q_SIZE));
        write_u32(&mut t, REG_QUEUE_DESC_LOW, DESC_ADDR as u32);
        write_u32(&mut t, REG_QUEUE_DESC_HIGH, (DESC_ADDR >> 32) as u32);
        write_u32(&mut t, REG_QUEUE_DRIVER_LOW, AVAIL_ADDR as u32);
        write_u32(&mut t, REG_QUEUE_DRIVER_HIGH, (AVAIL_ADDR >> 32) as u32);
        write_u32(&mut t, REG_QUEUE_DEVICE_LOW, USED_ADDR as u32);
        write_u32(&mut t, REG_QUEUE_DEVICE_HIGH, (USED_ADDR >> 32) as u32);
        write_u32(&mut t, REG_QUEUE_READY, 1);
        write_u32(
            &mut t,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        );

        // One QueueNotify must return after at most Q_SIZE pops.
        write_u32(&mut t, REG_QUEUE_NOTIFY, 0);
        let used_after_first = mem_worker
            .load_u16(GuestAddress(USED_ADDR + 2), Ordering::Acquire)
            .expect("used idx");
        let avail_after_first = mem_worker
            .load_u16(GuestAddress(AVAIL_ADDR + 2), Ordering::Acquire)
            .expect("avail idx");
        let irq_after_first = irq.used.load(Ordering::Acquire);
        let active_after_first = t.is_active();

        // A second QueueNotify processes the next Q_SIZE chains and returns cleanly.
        write_u32(&mut t, REG_QUEUE_NOTIFY, 0);
        let used_after_second = mem_worker
            .load_u16(GuestAddress(USED_ADDR + 2), Ordering::Acquire)
            .expect("used idx 2");
        let irq_after_second = irq.used.load(Ordering::Acquire);
        let active_after_second = t.is_active();
        let _ = done_tx.send((
            used_after_first,
            avail_after_first,
            irq_after_first,
            active_after_first,
            used_after_second,
            irq_after_second,
            active_after_second,
        ));
    });

    let mut guard = ThreadGuard {
        stop: Arc::clone(&stop),
        handle: Some(worker),
    };

    let result = done_rx.recv_timeout(Duration::from_secs(2));
    match result {
        Ok((
            used_after_first,
            avail_after_first,
            irq_after_first,
            active_after_first,
            used_after_second,
            irq_after_second,
            active_after_second,
        )) => {
            drop(guard);
            assert!(active_after_first, "device should remain active");
            assert_eq!(used_after_first, BATCH, "expected at most BATCH pops");
            assert_eq!(
                avail_after_first,
                BATCH.wrapping_mul(2),
                "aliasing read must have advanced avail.idx"
            );
            assert_eq!(irq_after_first, 1);
            assert!(active_after_second, "device should stay active");
            assert_eq!(used_after_second, BATCH.wrapping_mul(2));
            assert_eq!(reads.load(Ordering::Acquire), 2);
            assert_eq!(irq_after_second, 2);
        }
        Err(_) => {
            let reads_seen = reads.load(Ordering::Acquire);
            let used_seen = mem
                .load_u16(GuestAddress(USED_ADDR + 2), Ordering::Acquire)
                .expect("used idx");
            guard.stop.store(true, Ordering::Release);
            if let Some(h) = guard.handle.take() {
                let _ = h.join();
            }
            panic!("queue_notify spun past 2s deadline (reads={reads_seen}, used_idx={used_seen})");
        }
    }
}

#[test]
fn read_only_block_omits_flush_feature_and_completes_flush_without_calling_backend() {
    let mem = make_mem();
    let mut scratch = vec![0u8; SCRATCH_SIZE];

    let mut ro_backend = MemBackend::new(vec![0u8; 1024]);
    ro_backend.fail_flush = true;
    let ro_flush_calls = Arc::clone(&ro_backend.flush_calls);
    let ro_blk = Block::new(ro_backend, true, 16).expect("ro block");
    assert_eq!(ro_blk.features() & VIRTIO_BLK_F_FLUSH, 0);
    assert_ne!(ro_blk.features() & VIRTIO_BLK_F_RO, 0);
    assert_eq!(ro_blk.features(), VIRTIO_BLK_F_SEG_MAX | VIRTIO_BLK_F_RO);

    let mut flush_hdr = [0u8; 16];
    flush_hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_FLUSH.to_le_bytes());
    mem.write(GuestAddress(RAM_BASE + 0x1000), &flush_hdr)
        .expect("hdr");
    mem.write(GuestAddress(RAM_BASE + 0x2000), &[0xff])
        .expect("status");

    let flush_chain = DescriptorChain {
        head: 0,
        readable: vec![Buffer {
            addr: GuestAddress(RAM_BASE + 0x1000),
            len: 16,
        }],
        writable: vec![Buffer {
            addr: GuestAddress(RAM_BASE + 0x2000),
            len: 1,
        }],
    };

    // Flush on read-only device completes OK without invoking backend.flush().
    let (used, _) = handle_request(
        &ro_blk.backend,
        1024,
        true,
        &flush_chain,
        &mem,
        &mut scratch,
    )
    .expect("ro flush");
    assert_eq!(used, 1);
    let mut st = [0u8; 1];
    mem.read(GuestAddress(RAM_BASE + 0x2000), &mut st)
        .expect("read status");
    assert_eq!(st[0], VIRTIO_BLK_S_OK);
    assert_eq!(ro_flush_calls.load(Ordering::Acquire), 0);

    // Read-write device advertises VIRTIO_BLK_F_FLUSH and invokes backend.flush().
    let rw_backend = MemBackend::new(vec![0u8; 1024]);
    let rw_flush_calls = Arc::clone(&rw_backend.flush_calls);
    let rw_blk = Block::new(rw_backend, false, 16).expect("rw block");
    assert_ne!(rw_blk.features() & VIRTIO_BLK_F_FLUSH, 0);
    mem.write(GuestAddress(RAM_BASE + 0x2000), &[0xff])
        .expect("status");
    let (used, _) = handle_request(
        &rw_blk.backend,
        1024,
        false,
        &flush_chain,
        &mem,
        &mut scratch,
    )
    .expect("rw flush");
    assert_eq!(used, 1);
    mem.read(GuestAddress(RAM_BASE + 0x2000), &mut st)
        .expect("read status");
    assert_eq!(st[0], VIRTIO_BLK_S_OK);
    assert_eq!(rw_flush_calls.load(Ordering::Acquire), 1);
}

#[test]
fn get_id_requires_exact_20_writable_data_bytes() {
    let mem = make_mem();
    let backend = MemBackend::new(vec![0u8; 1024]);
    let mut scratch = vec![0u8; SCRATCH_SIZE];

    let hdr_addr = RAM_BASE + 0x1000;
    let data_addr = RAM_BASE + 0x2000;
    let status_addr = RAM_BASE + 0x3000;
    let mut id_hdr = [0u8; 16];
    id_hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_GET_ID.to_le_bytes());
    mem.write(GuestAddress(hdr_addr), &id_hdr).expect("hdr");

    for bad_len in [19u32, 21, 532] {
        let fill = vec![0xa5u8; bad_len as usize];
        mem.write(GuestAddress(data_addr), &fill).expect("fill");
        mem.write(GuestAddress(status_addr), &[0xff]).expect("st");
        let chain = DescriptorChain {
            head: 0,
            readable: vec![Buffer {
                addr: GuestAddress(hdr_addr),
                len: 16,
            }],
            writable: vec![
                Buffer {
                    addr: GuestAddress(data_addr),
                    len: bad_len,
                },
                Buffer {
                    addr: GuestAddress(status_addr),
                    len: 1,
                },
            ],
        };
        let (used, _) = handle_request(&backend, 1024, false, &chain, &mem, &mut scratch)
            .expect("get_id bad_len");
        assert_eq!(used, 1, "bad_len={bad_len}: used_len");
        let mut st = [0u8; 1];
        mem.read(GuestAddress(status_addr), &mut st).expect("st");
        assert_eq!(st[0], VIRTIO_BLK_S_IOERR, "bad_len={bad_len}: status");
        let mut after = vec![0u8; bad_len as usize];
        mem.read(GuestAddress(data_addr), &mut after)
            .expect("read data");
        assert_eq!(after, fill, "bad_len={bad_len}: data must stay untouched");
    }

    // Exact 20 writable data bytes succeeds.
    mem.write(GuestAddress(data_addr), &[0xa5u8; VIRTIO_BLK_ID_BYTES])
        .expect("fill 20");
    mem.write(GuestAddress(status_addr), &[0xff]).expect("st");
    let good_chain = DescriptorChain {
        head: 0,
        readable: vec![Buffer {
            addr: GuestAddress(hdr_addr),
            len: 16,
        }],
        writable: vec![
            Buffer {
                addr: GuestAddress(data_addr),
                len: VIRTIO_BLK_ID_BYTES as u32,
            },
            Buffer {
                addr: GuestAddress(status_addr),
                len: 1,
            },
        ],
    };
    let (used, _) =
        handle_request(&backend, 1024, false, &good_chain, &mem, &mut scratch).expect("get_id 20");
    assert_eq!(used, (VIRTIO_BLK_ID_BYTES + 1) as u32);
    let mut st = [0u8; 1];
    mem.read(GuestAddress(status_addr), &mut st).expect("st");
    assert_eq!(st[0], VIRTIO_BLK_S_OK);
    let mut got_id = [0u8; VIRTIO_BLK_ID_BYTES];
    mem.read(GuestAddress(data_addr), &mut got_id)
        .expect("read id");
    assert_eq!(got_id, BLOCK_DEVICE_ID);
}

fn make_large_mem(size: usize) -> GuestMemory {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(size).expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
    host.release_region(region.id).expect("release_region");
    GuestMemory::new([(GuestAddress(RAM_BASE), Arc::new(ram))]).expect("GuestMemory::new")
}

fn bring_up_block(
    t: &mut MmioTransport,
    mem: &GuestMemory,
    irq: &dyn Interrupt,
    q_size: u16,
    desc: u64,
    avail: u64,
    used: u64,
) {
    let write_u32 = |t: &mut MmioTransport, off: u64, v: u32| {
        t.write(off, &v.to_le_bytes(), mem, irq);
    };
    write_u32(t, REG_STATUS, STATUS_ACKNOWLEDGE);
    write_u32(t, REG_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
    write_u32(t, REG_DRIVER_FEATURES_SEL, 1);
    write_u32(t, REG_DRIVER_FEATURES, 1);
    write_u32(
        t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
    );
    write_u32(t, REG_QUEUE_SEL, 0);
    write_u32(t, REG_QUEUE_NUM, u32::from(q_size));
    write_u32(t, REG_QUEUE_DESC_LOW, desc as u32);
    write_u32(t, REG_QUEUE_DESC_HIGH, (desc >> 32) as u32);
    write_u32(t, REG_QUEUE_DRIVER_LOW, avail as u32);
    write_u32(t, REG_QUEUE_DRIVER_HIGH, (avail >> 32) as u32);
    write_u32(t, REG_QUEUE_DEVICE_LOW, used as u32);
    write_u32(t, REG_QUEUE_DEVICE_HIGH, (used >> 32) as u32);
    write_u32(t, REG_QUEUE_READY, 1);
    write_u32(
        t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
    );
}

#[test]
fn block_notify_enforces_request_and_byte_budgets() {
    struct CountIrq(AtomicUsize);
    impl Interrupt for CountIrq {
        fn signal_used_queue(&self) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
        fn signal_config_change(&self) {}
    }

    // Part 1: request-count budget (queue filled past MAX_REQUESTS_PER_NOTIFY with 512 B reads).
    {
        const Q_SIZE: u16 = 128;
        const TOTAL_REQS: usize = MAX_REQUESTS_PER_NOTIFY + 10;
        const DESC_ADDR: u64 = RAM_BASE + 0x1000;
        const AVAIL_ADDR: u64 = RAM_BASE + 0x2000;
        const USED_ADDR: u64 = RAM_BASE + 0x3000;
        const HDR_BASE: u64 = RAM_BASE + 0x4000;
        const DATA_BASE: u64 = RAM_BASE + 0x8000;
        const STATUS_BASE: u64 = RAM_BASE + 0x2_0000;

        let mem = make_large_mem(256 * 1024);
        let mut disk = vec![0u8; TOTAL_REQS * 512];
        for sec in 0..TOTAL_REQS {
            disk[sec * 512..(sec + 1) * 512].fill((sec as u8).wrapping_mul(7).wrapping_add(1));
        }
        let irq = CountIrq(AtomicUsize::new(0));
        let blk = Block::new(MemBackend::new(disk.clone()), true, Q_SIZE).expect("block");
        let mut t = MmioTransport::new(Box::new(blk)).expect("transport");
        bring_up_block(&mut t, &mem, &irq, Q_SIZE, DESC_ADDR, AVAIL_ADDR, USED_ADDR);

        let write_desc = |idx: u16, addr: u64, len: u32, flags: u16, next: u16| {
            let mut raw = [0u8; 16];
            raw[0..8].copy_from_slice(&addr.to_le_bytes());
            raw[8..12].copy_from_slice(&len.to_le_bytes());
            raw[12..14].copy_from_slice(&flags.to_le_bytes());
            raw[14..16].copy_from_slice(&next.to_le_bytes());
            mem.write(GuestAddress(DESC_ADDR + u64::from(idx) * 16), &raw)
                .expect("desc");
        };

        for i in 0..TOTAL_REQS {
            let base_d = (i as u16) * 3;
            let hdr_addr = HDR_BASE + (i as u64) * 16;
            let data_addr = DATA_BASE + (i as u64) * 512;
            let st_addr = STATUS_BASE + (i as u64);
            let mut hdr = [0u8; 16];
            hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_IN.to_le_bytes());
            hdr[8..16].copy_from_slice(&(i as u64).to_le_bytes());
            mem.write(GuestAddress(hdr_addr), &hdr).expect("hdr");
            mem.write(GuestAddress(st_addr), &[0xff]).expect("st");
            write_desc(base_d, hdr_addr, 16, VIRTQ_DESC_F_NEXT, base_d + 1);
            write_desc(
                base_d + 1,
                data_addr,
                512,
                VIRTQ_DESC_F_WRITE | VIRTQ_DESC_F_NEXT,
                base_d + 2,
            );
            write_desc(base_d + 2, st_addr, 1, VIRTQ_DESC_F_WRITE, 0);
            mem.store_u16(
                GuestAddress(AVAIL_ADDR + 4 + (i as u64) * 2),
                base_d,
                Ordering::Relaxed,
            )
            .expect("avail ring");
        }
        mem.store_u16(
            GuestAddress(AVAIL_ADDR + 2),
            TOTAL_REQS as u16,
            Ordering::Release,
        )
        .expect("avail idx");

        // One notify must stop at MAX_REQUESTS_PER_NOTIFY and report more work remaining.
        assert!(
            t.notify_queue(0, &mem, &irq),
            "expected more work remaining after hitting request budget"
        );
        let used1 = mem
            .load_u16(GuestAddress(USED_ADDR + 2), Ordering::Acquire)
            .expect("used1");
        assert_eq!(
            usize::from(used1),
            MAX_REQUESTS_PER_NOTIFY,
            "single notify must stop at MAX_REQUESTS_PER_NOTIFY"
        );
        assert_eq!(irq.0.load(Ordering::Acquire), 1);

        // Second notify completes the remaining 10 requests and reports no more work.
        assert!(!t.notify_queue(0, &mem, &irq));
        let used2 = mem
            .load_u16(GuestAddress(USED_ADDR + 2), Ordering::Acquire)
            .expect("used2");
        assert_eq!(usize::from(used2), TOTAL_REQS);
        assert_eq!(irq.0.load(Ordering::Acquire), 2);
        for i in 0..TOTAL_REQS {
            let mut st = [0u8; 1];
            mem.read(GuestAddress(STATUS_BASE + (i as u64)), &mut st)
                .expect("st");
            assert_eq!(st[0], VIRTIO_BLK_S_OK);
            let mut got = [0u8; 512];
            mem.read(GuestAddress(DATA_BASE + (i as u64) * 512), &mut got)
                .expect("data");
            assert_eq!(got.as_slice(), &disk[i * 512..(i + 1) * 512]);
        }
    }

    // Part 2: byte budget (few requests whose data exceeds MAX_BYTES_PER_NOTIFY; a popped
    // chain that crosses the byte limit is completed in full before yielding).
    {
        const Q_SIZE: u16 = 16;
        const DESC_ADDR: u64 = RAM_BASE + 0x1000;
        const AVAIL_ADDR: u64 = RAM_BASE + 0x2000;
        const USED_ADDR: u64 = RAM_BASE + 0x3000;
        const HDR_BASE: u64 = RAM_BASE + 0x4000;
        const STATUS_BASE: u64 = RAM_BASE + 0x5000;
        const DATA_BASE: u64 = RAM_BASE + 0x1_0000;
        const REQ0_LEN: usize = 512 * 1024;
        const REQ1_LEN: usize = 768 * 1024;
        const REQ2_LEN: usize = 512;

        let mem = make_large_mem(2 * 1024 * 1024);
        let disk_len = REQ0_LEN + REQ1_LEN + REQ2_LEN;
        let disk: Vec<u8> = (0..disk_len).map(|i| ((i * 13) ^ 0x3a) as u8).collect();
        let irq = CountIrq(AtomicUsize::new(0));
        let blk = Block::new(MemBackend::new(disk.clone()), true, Q_SIZE).expect("block");
        let mut t = MmioTransport::new(Box::new(blk)).expect("transport");
        bring_up_block(&mut t, &mem, &irq, Q_SIZE, DESC_ADDR, AVAIL_ADDR, USED_ADDR);

        let write_desc = |idx: u16, addr: u64, len: u32, flags: u16, next: u16| {
            let mut raw = [0u8; 16];
            raw[0..8].copy_from_slice(&addr.to_le_bytes());
            raw[8..12].copy_from_slice(&len.to_le_bytes());
            raw[12..14].copy_from_slice(&flags.to_le_bytes());
            raw[14..16].copy_from_slice(&next.to_le_bytes());
            mem.write(GuestAddress(DESC_ADDR + u64::from(idx) * 16), &raw)
                .expect("desc");
        };

        let specs = [
            (0u64, REQ0_LEN, DATA_BASE),
            (
                (REQ0_LEN / 512) as u64,
                REQ1_LEN,
                DATA_BASE + REQ0_LEN as u64,
            ),
            (
                ((REQ0_LEN + REQ1_LEN) / 512) as u64,
                REQ2_LEN,
                DATA_BASE + (REQ0_LEN + REQ1_LEN) as u64,
            ),
        ];
        for (i, &(sector, len, data_addr)) in specs.iter().enumerate() {
            let base_d = (i as u16) * 3;
            let hdr_addr = HDR_BASE + (i as u64) * 16;
            let st_addr = STATUS_BASE + (i as u64);
            let mut hdr = [0u8; 16];
            hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_IN.to_le_bytes());
            hdr[8..16].copy_from_slice(&sector.to_le_bytes());
            mem.write(GuestAddress(hdr_addr), &hdr).expect("hdr");
            mem.write(GuestAddress(st_addr), &[0xff]).expect("st");
            write_desc(base_d, hdr_addr, 16, VIRTQ_DESC_F_NEXT, base_d + 1);
            write_desc(
                base_d + 1,
                data_addr,
                len as u32,
                VIRTQ_DESC_F_WRITE | VIRTQ_DESC_F_NEXT,
                base_d + 2,
            );
            write_desc(base_d + 2, st_addr, 1, VIRTQ_DESC_F_WRITE, 0);
            mem.store_u16(
                GuestAddress(AVAIL_ADDR + 4 + (i as u64) * 2),
                base_d,
                Ordering::Relaxed,
            )
            .expect("avail ring");
        }
        mem.store_u16(GuestAddress(AVAIL_ADDR + 2), 3, Ordering::Release)
            .expect("avail idx");

        // Request 0 (512 KiB < 1 MiB) + Request 1 (768 KiB -> cumulative 1.25 MiB >= 1 MiB)
        // must complete in full, then stop before Request 2 and report more work.
        assert!(
            t.notify_queue(0, &mem, &irq),
            "expected more work remaining after hitting byte budget"
        );
        assert_eq!(
            mem.load_u16(GuestAddress(USED_ADDR + 2), Ordering::Acquire)
                .expect("used1"),
            2,
            "single notify must stop once cumulative bytes reach MAX_BYTES_PER_NOTIFY"
        );
        // Request 1 was completed in full, never half-done.
        let mut st1 = [0u8; 1];
        mem.read(GuestAddress(STATUS_BASE + 1), &mut st1)
            .expect("st1");
        assert_eq!(st1[0], VIRTIO_BLK_S_OK);
        let mut got1 = vec![0u8; REQ1_LEN];
        mem.read(GuestAddress(DATA_BASE + REQ0_LEN as u64), &mut got1)
            .expect("got1");
        assert_eq!(got1.as_slice(), &disk[REQ0_LEN..REQ0_LEN + REQ1_LEN]);

        // Request 2 has not started yet, then finishes on the next pass.
        let mut st2 = [0u8; 1];
        mem.read(GuestAddress(STATUS_BASE + 2), &mut st2)
            .expect("st2 before");
        assert_eq!(st2[0], 0xff);
        assert!(!t.notify_queue(0, &mem, &irq));
        assert_eq!(
            mem.load_u16(GuestAddress(USED_ADDR + 2), Ordering::Acquire)
                .expect("used2"),
            3
        );
        mem.read(GuestAddress(STATUS_BASE + 2), &mut st2)
            .expect("st2 after");
        assert_eq!(st2[0], VIRTIO_BLK_S_OK);
        let mut got2 = [0u8; REQ2_LEN];
        mem.read(
            GuestAddress(DATA_BASE + (REQ0_LEN + REQ1_LEN) as u64),
            &mut got2,
        )
        .expect("got2");
        assert_eq!(got2.as_slice(), &disk[REQ0_LEN + REQ1_LEN..]);
    }
}

#[test]
fn block_device_loop_completes_all_queued_requests_from_one_notify_without_stranding() {
    struct CountIrq(AtomicUsize);
    impl Interrupt for CountIrq {
        fn signal_used_queue(&self) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
        fn signal_config_change(&self) {}
    }

    struct WorkerGuard {
        stop: Arc<AtomicBool>,
        notify: Arc<EventFd>,
        handle: Option<thread::JoinHandle<()>>,
    }
    impl Drop for WorkerGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = self.notify.signal();
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    const Q_SIZE: u16 = 256;
    const TOTAL_REQS: usize = MAX_REQUESTS_PER_NOTIFY * 3 + 5; // 53 requests (> 3 budgets)
    const DESC_ADDR: u64 = RAM_BASE + 0x1000;
    const AVAIL_ADDR: u64 = RAM_BASE + 0x3000;
    const USED_ADDR: u64 = RAM_BASE + 0x4000;
    const HDR_BASE: u64 = RAM_BASE + 0x6000;
    const STATUS_BASE: u64 = RAM_BASE + 0x8000;
    const DATA_BASE: u64 = RAM_BASE + 0x1_0000;

    let mem = Arc::new(make_large_mem(256 * 1024));
    let mut disk = vec![0u8; TOTAL_REQS * 512];
    for sec in 0..TOTAL_REQS {
        for b in 0..512 {
            disk[sec * 512 + b] = ((sec * 17 + b) & 0xff) as u8;
        }
    }
    let irq = Arc::new(CountIrq(AtomicUsize::new(0)));
    let blk = Block::new(MemBackend::new(disk.clone()), true, Q_SIZE).expect("block");
    let mut transport = MmioTransport::new(Box::new(blk)).expect("transport");
    bring_up_block(
        &mut transport,
        &mem,
        irq.as_ref(),
        Q_SIZE,
        DESC_ADDR,
        AVAIL_ADDR,
        USED_ADDR,
    );

    let write_desc = |idx: u16, addr: u64, len: u32, flags: u16, next: u16| {
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&addr.to_le_bytes());
        raw[8..12].copy_from_slice(&len.to_le_bytes());
        raw[12..14].copy_from_slice(&flags.to_le_bytes());
        raw[14..16].copy_from_slice(&next.to_le_bytes());
        mem.write(GuestAddress(DESC_ADDR + u64::from(idx) * 16), &raw)
            .expect("desc");
    };

    for i in 0..TOTAL_REQS {
        let base_d = (i as u16) * 3;
        let hdr_addr = HDR_BASE + (i as u64) * 16;
        let data_addr = DATA_BASE + (i as u64) * 512;
        let st_addr = STATUS_BASE + (i as u64);
        let mut hdr = [0u8; 16];
        hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_IN.to_le_bytes());
        hdr[8..16].copy_from_slice(&(i as u64).to_le_bytes());
        mem.write(GuestAddress(hdr_addr), &hdr).expect("hdr");
        mem.write(GuestAddress(st_addr), &[0xff]).expect("st");
        write_desc(base_d, hdr_addr, 16, VIRTQ_DESC_F_NEXT, base_d + 1);
        write_desc(
            base_d + 1,
            data_addr,
            512,
            VIRTQ_DESC_F_WRITE | VIRTQ_DESC_F_NEXT,
            base_d + 2,
        );
        write_desc(base_d + 2, st_addr, 1, VIRTQ_DESC_F_WRITE, 0);
        mem.store_u16(
            GuestAddress(AVAIL_ADDR + 4 + (i as u64) * 2),
            base_d,
            Ordering::Relaxed,
        )
        .expect("avail ring");
    }
    mem.store_u16(
        GuestAddress(AVAIL_ADDR + 2),
        TOTAL_REQS as u16,
        Ordering::Release,
    )
    .expect("avail idx");

    let transport = Arc::new(Mutex::new(transport));
    let notify = Arc::new(EventFd::new().expect("EventFd::new"));
    let stop = Arc::new(AtomicBool::new(false));
    let passes = Arc::new(AtomicUsize::new(0));

    let t_worker = Arc::clone(&transport);
    let mem_worker = Arc::clone(&mem);
    let irq_worker = Arc::clone(&irq);
    let notify_worker = Arc::clone(&notify);
    let stop_worker = Arc::clone(&stop);
    let passes_worker = Arc::clone(&passes);
    let handle = thread::spawn(move || {
        while !stop_worker.load(Ordering::SeqCst) {
            if notify_worker.wait().is_err() {
                break;
            }
            if stop_worker.load(Ordering::SeqCst) {
                break;
            }
            let more = {
                let mut guard = t_worker.lock().expect("transport lock");
                guard.notify_queue(0, &mem_worker, irq_worker.as_ref())
            };
            passes_worker.fetch_add(1, Ordering::AcqRel);
            if more && !stop_worker.load(Ordering::SeqCst) {
                let _ = notify_worker.signal();
            }
        }
    });
    let guard = WorkerGuard {
        stop: Arc::clone(&stop),
        notify: Arc::clone(&notify),
        handle: Some(handle),
    };

    // Single notification must drain all 53 requests across multiple budgeted passes.
    notify.signal().expect("single notify");
    let deadline = Instant::now() + Duration::from_secs(5);
    while mem
        .load_u16(GuestAddress(USED_ADDR + 2), Ordering::Acquire)
        .expect("used idx")
        < TOTAL_REQS as u16
    {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for all {TOTAL_REQS} completions"
        );
        thread::sleep(Duration::from_millis(1));
    }

    // Wait briefly to confirm the worker thread stays idle and does not spin.
    let passes_at_done = passes.load(Ordering::Acquire);
    thread::sleep(Duration::from_millis(20));
    let passes_after_idle = passes.load(Ordering::Acquire);
    assert_eq!(
        passes_at_done, passes_after_idle,
        "device thread spun after draining queue"
    );
    assert_eq!(
        passes_at_done,
        TOTAL_REQS.div_ceil(MAX_REQUESTS_PER_NOTIFY),
        "expected exact number of budgeted passes"
    );
    assert_eq!(irq.0.load(Ordering::Acquire), passes_at_done);

    drop(guard);

    for i in 0..TOTAL_REQS {
        let mut st = [0u8; 1];
        mem.read(GuestAddress(STATUS_BASE + (i as u64)), &mut st)
            .expect("st");
        assert_eq!(st[0], VIRTIO_BLK_S_OK);
        let mut got = [0u8; 512];
        mem.read(GuestAddress(DATA_BASE + (i as u64) * 512), &mut got)
            .expect("data");
        assert_eq!(got.as_slice(), &disk[i * 512..(i + 1) * 512]);
    }
}
