use crate::asm::{Asm64, COND_NE, build_arm64_image};
use crate::helpers::{TINY_DEADLINE, TempDir, kvm_available, read_guest_u64};
use crate::snapshot_round_trip::{emit_virtio_mmio_write, emit_virtio_queue_setup, write_vq_desc};
use rvisor_kernel_platform::dirty_page_bytes;
use rvisor_vivid::arm64::layout::{MIN_RAM_BYTES, RAM_BASE, UART_ADDR, virtio_mmio_addr};
use rvisor_vivid::arm64::{Arm64Machine, ConsoleConfig, MachineConfig, MachineExit};
use rvisor_vivid::mmio::{
    REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL, REG_QUEUE_NOTIFY, REG_STATUS, STATUS_ACKNOWLEDGE,
    STATUS_DRIVER, STATUS_DRIVER_OK, STATUS_FEATURES_OK,
};
use rvisor_vivid::queue::VIRTQ_DESC_F_WRITE;
use rvisor_vivid::{Error, RamPiece, console};
use std::fs::{self, File, OpenOptions};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::time::Instant;

// ---------------------------------------------------------------------------
// Tests 15..17: Private file-backed mapped restore (`Arm64Machine::restore_mapped`)
// ---------------------------------------------------------------------------

const MAPPED_TARGET_OFF: u64 = 0x40_0000;
const MAPPED_SENTINEL_OFF: u64 = 0x41_0000;
const MAPPED_SENTINEL_VAL: u64 = 0x1122_3344_5566_7788;

fn build_mapped_sibling_guest_image() -> Vec<u8> {
    let con_base = virtio_mmio_addr(0).expect("console mmio").raw();
    const Q_SIZE: u32 = 16;
    const IMAGE_SIZE: u64 = 0x2_0000;
    const CON_RX_DESC_OFF: usize = 0x1_0000;
    const CON_RX_AVAIL_OFF: usize = 0x1_1000;
    const CON_RX_USED_OFF: usize = 0x1_2000;
    const CON_RX_BUF_OFF: usize = 0x1_3000;

    let base = RAM_BASE.raw();
    let con_rx_desc_addr = base + CON_RX_DESC_OFF as u64;
    let con_rx_avail_addr = base + CON_RX_AVAIL_OFF as u64;
    let con_rx_used_addr = base + CON_RX_USED_OFF as u64;
    let con_rx_buf_addr = base + CON_RX_BUF_OFF as u64;
    let target_addr = base + MAPPED_TARGET_OFF;
    let sentinel_addr = base + MAPPED_SENTINEL_OFF;

    let mut con_rx_desc = vec![0u8; 16 * 16];
    write_vq_desc(
        &mut con_rx_desc,
        0,
        con_rx_buf_addr,
        64,
        VIRTQ_DESC_F_WRITE,
        0,
    );
    let mut con_rx_avail = vec![0u8; 64];
    con_rx_avail[2..4].copy_from_slice(&1u16.to_le_bytes());
    con_rx_avail[4..6].copy_from_slice(&0u16.to_le_bytes());

    let mut code = Asm64::new();
    // Write a sentinel word on a separate 64 KiB-aligned page from target_addr.
    code.mov_u64(1, sentinel_addr);
    code.mov_u64(2, MAPPED_SENTINEL_VAL);
    code.stlr_x(2, 1);

    // Bring up virtio-console RX queue (queue 0).
    code.mov_u64(24, con_base);
    emit_virtio_mmio_write(&mut code, 24, REG_STATUS, 0);
    emit_virtio_mmio_write(&mut code, 24, REG_STATUS, STATUS_ACKNOWLEDGE);
    emit_virtio_mmio_write(
        &mut code,
        24,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER,
    );
    emit_virtio_mmio_write(&mut code, 24, REG_DRIVER_FEATURES_SEL, 0);
    emit_virtio_mmio_write(&mut code, 24, REG_DRIVER_FEATURES, 0);
    emit_virtio_mmio_write(&mut code, 24, REG_DRIVER_FEATURES_SEL, 1);
    emit_virtio_mmio_write(&mut code, 24, REG_DRIVER_FEATURES, 1);
    emit_virtio_mmio_write(
        &mut code,
        24,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
    );
    emit_virtio_queue_setup(
        &mut code,
        24,
        0,
        Q_SIZE,
        con_rx_desc_addr,
        con_rx_avail_addr,
        con_rx_used_addr,
    );
    emit_virtio_mmio_write(
        &mut code,
        24,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
    );
    code.dsb_sy();
    emit_virtio_mmio_write(&mut code, 24, REG_QUEUE_NOTIFY, 0);

    // Emit 'R' on the 8250 UART, then spin until 1 console RX buffer completes.
    code.mov_u64(10, UART_ADDR.raw());
    code.emit_uart_str(10, 2, b"R");

    code.mov_u64(1, con_rx_used_addr + 2);
    let wait_rx = code.pos();
    code.ldarh(2, 1);
    code.cmp_w_imm(2, 1);
    code.b_cond_back(COND_NE, wait_rx);

    // Store (0x5544_3322_1100_0000 | byte) at target_addr, read back its low byte, emit 'D'+byte.
    code.mov_u64(1, con_rx_buf_addr);
    code.ldrb(3, 1, 0);
    code.mov_u64(4, 0x5544_3322_1100_0000);
    code.orr_x_reg(4, 4, 3);
    code.mov_u64(5, target_addr);
    code.stlr_x(4, 5);
    code.ldrb(6, 5, 0);
    code.emit_uart_str(10, 2, b"D");
    code.strb(6, 10, 0);
    code.emit(Asm64::b_rel(0));

    build_arm64_image(
        0,
        IMAGE_SIZE,
        0,
        code.words(),
        &[
            (CON_RX_DESC_OFF, &con_rx_desc),
            (CON_RX_AVAIL_OFF, &con_rx_avail),
        ],
    )
}

#[test]
fn mapped_restore_isolates_siblings_preserves_image_and_matches_reader() {
    if !kvm_available() {
        return;
    }

    let t0 = Instant::now();
    let tmp = TempDir::new("mapped-siblings");
    let img_path = tmp.path().join("ram.img");
    let make_cfg = || MachineConfig {
        ram_bytes: MIN_RAM_BYTES,
        vcpus: 1,
        initrd: None,
        extra_cmdline: String::new(),
        console: ConsoleConfig {
            output_capacity: 4096,
            input_capacity: 4096,
            input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: None,
        output_capacity: 4096,
        agent_channel: None,
        extra: Default::default(),
    };

    let image = build_mapped_sibling_guest_image();
    let mut orig = Arm64Machine::start(make_cfg(), &mut Cursor::new(&image))
        .expect("start original sibling guest");
    assert!(
        orig.wait_serial(b"R", Instant::now() + TINY_DEADLINE),
        "original guest did not reach ready marker"
    );
    orig.pause().expect("pause original guest");
    let state = orig.save_state().expect("save_state");
    {
        let mut img_file = File::create(&img_path).expect("create ram.img");
        orig.save_ram(&mut img_file).expect("save_ram to file");
        img_file.flush().expect("flush ram.img");
    }
    assert_eq!(orig.stop(), MachineExit::Stopped);
    drop(orig);

    let original_bytes = fs::read(&img_path).expect("read original image");
    assert_eq!(original_bytes.len() as u64, MIN_RAM_BYTES);
    let img_fd = File::open(&img_path).expect("open image ro");
    let whole_piece = [RamPiece {
        image_offset: 0,
        file: img_fd.as_fd(),
        file_offset: 0,
        len: MIN_RAM_BYTES,
    }];

    // Restore two sibling machines concurrently from the same image file.
    let prep_a =
        Arm64Machine::restore_mapped(make_cfg(), &state, &whole_piece).expect("restore_mapped A");
    prep_a
        .populate_ram(0, 2 * dirty_page_bytes())
        .expect("populate_ram A");
    let mut mach_a = prep_a.start().expect("start A");
    let mut mach_b = Arm64Machine::restore_mapped(make_cfg(), &state, &whole_piece)
        .expect("restore_mapped B")
        .start()
        .expect("start B");

    assert_eq!(mach_a.write_console_input(b"A"), 1);
    assert_eq!(mach_b.write_console_input(b"B"), 1);
    assert!(
        mach_a.wait_serial(b"DA", Instant::now() + TINY_DEADLINE),
        "machine A did not emit read-back byte (serial={:?})",
        String::from_utf8_lossy(&mach_a.serial_output().snapshot())
    );
    assert!(
        mach_b.wait_serial(b"DB", Instant::now() + TINY_DEADLINE),
        "machine B did not emit read-back byte (serial={:?})",
        String::from_utf8_lossy(&mach_b.serial_output().snapshot())
    );

    mach_a.pause().expect("pause A");
    mach_b.pause().expect("pause B");

    let target_addr = RAM_BASE.raw() + MAPPED_TARGET_OFF;
    assert_eq!(
        read_guest_u64(&mach_a, target_addr),
        0x5544_3322_1100_0000 | u64::from(b'A')
    );
    assert_eq!(
        read_guest_u64(&mach_b, target_addr),
        0x5544_3322_1100_0000 | u64::from(b'B')
    );

    // Save RAM of A after its write and verify it reflects A's write and matches original elsewhere.
    let mut saved_a = Vec::new();
    mach_a.save_ram(&mut saved_a).expect("save_ram of A");
    assert_eq!(saved_a.len() as u64, MIN_RAM_BYTES);
    let target_off = MAPPED_TARGET_OFF as usize;
    assert_eq!(
        &saved_a[target_off..target_off + 8],
        &(0x5544_3322_1100_0000u64 | u64::from(b'A')).to_le_bytes()
    );
    let sentinel_off = MAPPED_SENTINEL_OFF as usize;
    assert_eq!(
        &saved_a[sentinel_off..sentinel_off + 8],
        &original_bytes[sentinel_off..sentinel_off + 8]
    );
    assert_eq!(&saved_a[..64], &original_bytes[..64]);

    assert_eq!(mach_a.stop(), MachineExit::Stopped);
    assert_eq!(mach_b.stop(), MachineExit::Stopped);
    drop(mach_a);
    drop(mach_b);

    // Backing image file is byte-for-byte unchanged after both siblings ran and stopped.
    assert_eq!(
        fs::read(&img_path).expect("re-read image"),
        original_bytes,
        "backing image file was modified by restored siblings"
    );

    // Mapped restore and reader restore from the same image reach the same guest-visible result.
    let mut reader_file = File::open(&img_path).expect("open image for reader");
    let mut mach_reader = Arm64Machine::restore(make_cfg(), &state, &mut reader_file)
        .expect("reader restore")
        .start()
        .expect("start reader");
    let mut mach_mapped = Arm64Machine::restore_mapped(make_cfg(), &state, &whole_piece)
        .expect("mapped restore")
        .start()
        .expect("start mapped");
    assert_eq!(mach_reader.write_console_input(b"Z"), 1);
    assert_eq!(mach_mapped.write_console_input(b"Z"), 1);
    assert!(mach_reader.wait_serial(b"DZ", Instant::now() + TINY_DEADLINE));
    assert!(mach_mapped.wait_serial(b"DZ", Instant::now() + TINY_DEADLINE));
    mach_reader.pause().expect("pause reader");
    mach_mapped.pause().expect("pause mapped");
    assert_eq!(
        read_guest_u64(&mach_reader, target_addr),
        read_guest_u64(&mach_mapped, target_addr)
    );
    assert_eq!(
        read_guest_u64(&mach_reader, RAM_BASE.raw() + MAPPED_SENTINEL_OFF),
        MAPPED_SENTINEL_VAL
    );
    assert_eq!(
        read_guest_u64(&mach_mapped, RAM_BASE.raw() + MAPPED_SENTINEL_OFF),
        MAPPED_SENTINEL_VAL
    );
    assert_eq!(mach_reader.stop(), MachineExit::Stopped);
    assert_eq!(mach_mapped.stop(), MachineExit::Stopped);

    eprintln!(
        "arm64 mapped_restore sibling isolation + reader parity completed in {:?}",
        t0.elapsed()
    );
}

#[test]
fn mapped_restore_over_sparse_image_reads_holes_as_zero_and_keeps_writes_private() {
    if !kvm_available() {
        return;
    }

    // arm64 `ram_regions` always returns a single contiguous region `(RAM_BASE, ram_bytes)` up to
    // `IPA_LIMIT` (1 TiB), so multi-region splitting cannot be triggered on arm64. This test
    // covers a sparse file hole, an uncovered gap between pieces, and private writes in one region.
    const IMAGE_SIZE: u64 = 0x2_0000;
    const TRIGGER_OFF: u64 = 0x1_0000;
    const HOLE_OFF: u64 = 0x100_0000; // 16 MiB: inside piece 0's sparse hole
    const PIECE0_LEN: u64 = 0x180_0000; // 24 MiB
    const UNCOVERED_OFF: u64 = 0x200_0000; // 32 MiB: uncovered gap between pieces
    const PIECE1_OFF: u64 = 0x300_0000; // 48 MiB
    const HIGH_MARKER_OFF: u64 = MIN_RAM_BYTES - 0x1_0000; // last 64 KiB page
    const WRITE_PATTERN: u64 = 0x7766_5544_3322_1100;

    let base = RAM_BASE.raw();
    let trigger_addr = base + TRIGGER_OFF;
    let hole_addr = base + HOLE_OFF;
    let uncovered_addr = base + UNCOVERED_OFF;
    let high_marker_addr = base + HIGH_MARKER_OFF;

    let mut code = Asm64::new();
    code.mov_u64(10, UART_ADDR.raw());
    code.emit_uart_str(10, 2, b"R");

    code.mov_u64(1, trigger_addr);
    let wait_trigger = code.pos();
    code.ldarb(2, 1);
    code.cbz_w_back(2, wait_trigger);

    // Check sparse file hole reads as zero -> emit 'Z' (or 'X' if non-zero).
    code.mov_u64(1, hole_addr);
    code.ldr_x(2, 1, 0);
    let hole_zero = code.cbz_x_placeholder(2);
    code.emit_uart_str(10, 3, b"X");
    let after_hole = code.b_placeholder();
    let hole_zero_lbl = code.pos();
    code.patch_cbz_x(hole_zero, 2, hole_zero_lbl);
    code.emit_uart_str(10, 3, b"Z");
    let after_hole_lbl = code.pos();
    code.patch_b(after_hole, after_hole_lbl);

    // Check uncovered inter-piece gap reads as zero -> emit 'U' (or 'X' if non-zero).
    code.mov_u64(1, uncovered_addr);
    code.ldr_x(2, 1, 0);
    let uncov_zero = code.cbz_x_placeholder(2);
    code.emit_uart_str(10, 3, b"X");
    let after_uncov = code.b_placeholder();
    let uncov_zero_lbl = code.pos();
    code.patch_cbz_x(uncov_zero, 2, uncov_zero_lbl);
    code.emit_uart_str(10, 3, b"U");
    let after_uncov_lbl = code.pos();
    code.patch_b(after_uncov, after_uncov_lbl);

    // Read marker byte from piece 1 near the top of RAM and emit it.
    code.mov_u64(1, high_marker_addr);
    code.ldrb(2, 1, 0);
    code.strb(2, 10, 0);

    // Write into both the sparse hole page and the mapped high page; neither may touch the file.
    code.mov_u64(3, WRITE_PATTERN);
    code.mov_u64(1, hole_addr + 8);
    code.stlr_x(3, 1);
    code.mov_u64(1, high_marker_addr + 8);
    code.stlr_x(3, 1);

    code.emit_uart_str(10, 2, b"!");
    code.emit(Asm64::b_rel(0));

    let image = build_arm64_image(0, IMAGE_SIZE, 0, code.words(), &[]);
    let make_cfg = || MachineConfig {
        ram_bytes: MIN_RAM_BYTES,
        vcpus: 1,
        initrd: None,
        extra_cmdline: String::new(),
        console: ConsoleConfig {
            output_capacity: 4096,
            input_capacity: 4096,
            input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: None,
        output_capacity: 4096,
        agent_channel: None,
        extra: Default::default(),
    };

    let t0 = Instant::now();
    let tmp = TempDir::new("mapped-sparse");
    let img_path = tmp.path().join("sparse.img");

    let mut orig =
        Arm64Machine::start(make_cfg(), &mut Cursor::new(&image)).expect("start sparse guest");
    assert!(
        orig.wait_serial(b"R", Instant::now() + TINY_DEADLINE),
        "sparse guest did not reach ready marker"
    );
    orig.pause().expect("pause sparse guest");
    let state = orig.save_state().expect("save_state sparse");

    let mut low_head = vec![0u8; IMAGE_SIZE as usize];
    orig.read_guest_memory(RAM_BASE, &mut low_head)
        .expect("read low head");
    low_head[TRIGGER_OFF as usize] = 1;
    assert_eq!(orig.stop(), MachineExit::Stopped);
    drop(orig);

    {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&img_path)
            .expect("create sparse.img");
        f.set_len(MIN_RAM_BYTES).expect("set_len sparse.img");
        f.seek(SeekFrom::Start(0)).expect("seek 0");
        f.write_all(&low_head).expect("write low head");
        f.seek(SeekFrom::Start(HIGH_MARKER_OFF))
            .expect("seek high marker");
        f.write_all(b"H").expect("write high marker");
        f.flush().expect("flush sparse.img");
    }

    let img_fd = File::open(&img_path).expect("open sparse.img ro");
    let pieces = [
        RamPiece {
            image_offset: 0,
            file: img_fd.as_fd(),
            file_offset: 0,
            len: PIECE0_LEN,
        },
        RamPiece {
            image_offset: PIECE1_OFF,
            file: img_fd.as_fd(),
            file_offset: PIECE1_OFF,
            len: MIN_RAM_BYTES - PIECE1_OFF,
        },
    ];
    let mut restored = Arm64Machine::restore_mapped(make_cfg(), &state, &pieces)
        .expect("restore_mapped sparse")
        .start()
        .expect("start sparse restored");
    assert!(
        restored.wait_serial(b"ZUH!", Instant::now() + TINY_DEADLINE),
        "sparse restored guest did not emit expected ZUH! (serial={:?})",
        String::from_utf8_lossy(&restored.serial_output().snapshot())
    );
    restored.pause().expect("pause sparse restored");
    assert_eq!(read_guest_u64(&restored, hole_addr + 8), WRITE_PATTERN);
    assert_eq!(
        read_guest_u64(&restored, high_marker_addr + 8),
        WRITE_PATTERN
    );
    assert_eq!(restored.stop(), MachineExit::Stopped);
    drop(restored);

    // Confirm the sparse file stayed zero at both written offsets.
    let mut verify = File::open(&img_path).expect("re-open sparse.img");
    for off in [HOLE_OFF + 8, HIGH_MARKER_OFF + 8] {
        verify.seek(SeekFrom::Start(off)).expect("seek verify");
        let mut disk_bytes = [0xffu8; 8];
        verify.read_exact(&mut disk_bytes).expect("read disk bytes");
        assert_eq!(
            disk_bytes, [0u8; 8],
            "sparse file at offset {off:#x} was modified"
        );
    }

    eprintln!(
        "arm64 mapped_restore sparse image + uncovered gap completed in {:?}",
        t0.elapsed()
    );
}

#[test]
fn mapped_restore_refuses_invalid_pieces_before_mapping() {
    if !kvm_available() {
        return;
    }

    let t0 = Instant::now();
    let ps = dirty_page_bytes();
    let tmp = TempDir::new("mapped-refusals");
    let small_path = tmp.path().join("small.img");
    {
        let f = File::create(&small_path).expect("create small.img");
        f.set_len(4 * ps).expect("set_len small.img");
    }
    let small_fd = File::open(&small_path).expect("open small.img");
    let dir_fd = File::open(tmp.path()).expect("open dir");

    let make_cfg = || MachineConfig {
        ram_bytes: MIN_RAM_BYTES,
        vcpus: 1,
        initrd: None,
        extra_cmdline: String::new(),
        console: ConsoleConfig {
            output_capacity: 4096,
            input_capacity: 4096,
            input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: None,
        output_capacity: 4096,
        agent_channel: None,
        extra: Default::default(),
    };

    let mut spin = Asm64::new();
    spin.emit(Asm64::b_rel(0));
    let spin_img = build_arm64_image(0, 0x1000, 0, spin.words(), &[]);
    let mut orig = Arm64Machine::start(make_cfg(), &mut Cursor::new(&spin_img))
        .expect("start spin guest for state");
    orig.pause().expect("pause");
    let state = orig.save_state().expect("save_state");
    assert_eq!(orig.stop(), MachineExit::Stopped);
    drop(orig);

    assert_eq!(
        Arm64Machine::restore_mapped(
            make_cfg(),
            &state,
            &[RamPiece {
                image_offset: 0,
                file: small_fd.as_fd(),
                file_offset: 0,
                len: 0,
            }],
        )
        .err(),
        Some(Error::RamPieceEmpty)
    );

    assert_eq!(
        Arm64Machine::restore_mapped(
            make_cfg(),
            &state,
            &[RamPiece {
                image_offset: 1,
                file: small_fd.as_fd(),
                file_offset: 0,
                len: ps,
            }],
        )
        .err(),
        Some(Error::RamPieceNotAligned {
            field: "image_offset",
            value: 1,
            align: ps,
        })
    );

    assert_eq!(
        Arm64Machine::restore_mapped(
            make_cfg(),
            &state,
            &[RamPiece {
                image_offset: 0,
                file: small_fd.as_fd(),
                file_offset: 1,
                len: ps,
            }],
        )
        .err(),
        Some(Error::RamPieceNotAligned {
            field: "file_offset",
            value: 1,
            align: ps,
        })
    );

    assert_eq!(
        Arm64Machine::restore_mapped(
            make_cfg(),
            &state,
            &[RamPiece {
                image_offset: 0,
                file: small_fd.as_fd(),
                file_offset: 0,
                len: ps + 1,
            }],
        )
        .err(),
        Some(Error::RamPieceNotAligned {
            field: "len",
            value: ps + 1,
            align: ps,
        })
    );

    assert_eq!(
        Arm64Machine::restore_mapped(
            make_cfg(),
            &state,
            &[RamPiece {
                image_offset: MIN_RAM_BYTES - ps,
                file: small_fd.as_fd(),
                file_offset: 0,
                len: 2 * ps,
            }],
        )
        .err(),
        Some(Error::RamPieceOutOfBounds {
            image_offset: MIN_RAM_BYTES - ps,
            len: 2 * ps,
            ram_bytes: MIN_RAM_BYTES,
        })
    );

    assert_eq!(
        Arm64Machine::restore_mapped(
            make_cfg(),
            &state,
            &[
                RamPiece {
                    image_offset: 0,
                    file: small_fd.as_fd(),
                    file_offset: 0,
                    len: 2 * ps,
                },
                RamPiece {
                    image_offset: ps,
                    file: small_fd.as_fd(),
                    file_offset: 0,
                    len: 2 * ps,
                },
            ],
        )
        .err(),
        Some(Error::RamPieceOverlap)
    );

    assert_eq!(
        Arm64Machine::restore_mapped(
            make_cfg(),
            &state,
            &[RamPiece {
                image_offset: 0,
                file: small_fd.as_fd(),
                file_offset: 3 * ps,
                len: 2 * ps,
            }],
        )
        .err(),
        Some(Error::RamPieceFileTooShort {
            file_offset: 3 * ps,
            len: 2 * ps,
            file_len: 4 * ps,
        })
    );

    assert_eq!(
        Arm64Machine::restore_mapped(
            make_cfg(),
            &state,
            &[RamPiece {
                image_offset: 0,
                file: dir_fd.as_fd(),
                file_offset: 0,
                len: ps,
            }],
        )
        .err(),
        Some(Error::RamPieceNotRegularFile)
    );

    eprintln!(
        "arm64 mapped_restore refusal checks completed in {:?}",
        t0.elapsed()
    );
}
