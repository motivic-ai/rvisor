use std::fs::{self, File, OpenOptions};
use std::io::{Cursor, Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::time::{Duration, Instant};

use rvisor_kernel_core::PlatformError;
use rvisor_kernel_platform::{Kvm, dirty_page_bytes};
use rvisor_vivid::console;
use rvisor_vivid::error::Error;
use rvisor_vivid::loader::EM_X86_64;
use rvisor_vivid::mem::GuestAddress;
use rvisor_vivid::ram_image::RamPiece;
use rvisor_vivid::x86_64::layout::{
    HIGH_RAM_START, MIN_RAM_BYTES, MMIO_WINDOW_START, RAM_ALIGN, virtio_mmio_addr,
};
use rvisor_vivid::x86_64::{ConsoleConfig, MachineConfig, MachineExit, X86_64Machine};

use crate::helpers::temp_dir;

const DEADLINE: Duration = Duration::from_secs(10);
const SEG_BASE: u64 = 0x10_0000;
const TARGET_ADDR: u64 = 0x20_0000;
const SENTINEL_ADDR: u64 = 0x20_1000;
const TRIGGER_OFF: usize = 0x0f00;

struct StopOnDrop(X86_64Machine);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        let _ = self.0.stop();
    }
}

fn require_kvm() -> bool {
    match Kvm::open() {
        Ok(_) => true,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping Vivid mapped-restore test: /dev/kvm is not available");
            false
        }
        Err(err) => panic!("unexpected Kvm::open() error: {err:?}"),
    }
}

fn make_cfg(ram_bytes: u64) -> MachineConfig {
    MachineConfig {
        ram_bytes,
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
    }
}

fn build_single_seg_elf(paddr: u64, entry: u64, seg: &[u8]) -> Vec<u8> {
    const EHDR: usize = 64;
    const PHDR: usize = 56;
    const PAYLOAD_OFF: usize = 0x1000;
    let mut img = vec![0u8; PAYLOAD_OFF + seg.len()];
    img[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
    img[4] = 2; // ELFCLASS64
    img[5] = 1; // ELFDATA2LSB
    img[6] = 1; // EV_CURRENT
    img[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    img[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
    img[20..24].copy_from_slice(&1u32.to_le_bytes());
    img[24..32].copy_from_slice(&entry.to_le_bytes());
    img[32..40].copy_from_slice(&(EHDR as u64).to_le_bytes());
    img[52..54].copy_from_slice(&(EHDR as u16).to_le_bytes());
    img[54..56].copy_from_slice(&(PHDR as u16).to_le_bytes());
    img[56..58].copy_from_slice(&1u16.to_le_bytes());

    img[EHDR..EHDR + 4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    img[EHDR + 8..EHDR + 16].copy_from_slice(&(PAYLOAD_OFF as u64).to_le_bytes());
    img[EHDR + 16..EHDR + 24].copy_from_slice(&paddr.to_le_bytes());
    img[EHDR + 24..EHDR + 32].copy_from_slice(&paddr.to_le_bytes());
    img[EHDR + 32..EHDR + 40].copy_from_slice(&(seg.len() as u64).to_le_bytes());
    img[EHDR + 40..EHDR + 48].copy_from_slice(&(seg.len() as u64).to_le_bytes());
    img[PAYLOAD_OFF..PAYLOAD_OFF + seg.len()].copy_from_slice(seg);
    img
}

// Builds 5 pages of 2 MiB identity page tables at `pml4_off` mapping [0, 1 GiB),
// [3 GiB, 4 GiB) (RAM below MMIO_WINDOW_START + MMIO above it), and [4 GiB, 5 GiB).
fn write_extended_page_tables(seg: &mut [u8], pml4_off: usize) {
    const PAGE_PRESENT_RW: u64 = 0x3;
    const PAGE_2M_RAM: u64 = 0x83;
    const PAGE_2M_MMIO: u64 = 0x93;

    let pdpt_off = pml4_off + 0x1000;
    let pd0_off = pml4_off + 0x2000;
    let pd3_off = pml4_off + 0x3000;
    let pd4_off = pml4_off + 0x4000;

    let pdpt_addr = SEG_BASE + pdpt_off as u64;
    let pd0_addr = SEG_BASE + pd0_off as u64;
    let pd3_addr = SEG_BASE + pd3_off as u64;
    let pd4_addr = SEG_BASE + pd4_off as u64;

    seg[pml4_off..pml4_off + 8].copy_from_slice(&(pdpt_addr | PAGE_PRESENT_RW).to_le_bytes());
    seg[pdpt_off..pdpt_off + 8].copy_from_slice(&(pd0_addr | PAGE_PRESENT_RW).to_le_bytes());
    seg[pdpt_off + 3 * 8..pdpt_off + 4 * 8]
        .copy_from_slice(&(pd3_addr | PAGE_PRESENT_RW).to_le_bytes());
    seg[pdpt_off + 4 * 8..pdpt_off + 5 * 8]
        .copy_from_slice(&(pd4_addr | PAGE_PRESENT_RW).to_le_bytes());

    for i in 0u64..512 {
        let idx = (i as usize) * 8;
        let e0 = (i * (2 * 1024 * 1024)) | PAGE_2M_RAM;
        seg[pd0_off + idx..pd0_off + idx + 8].copy_from_slice(&e0.to_le_bytes());

        let pa3 = 0xc000_0000u64 + i * (2 * 1024 * 1024);
        let flags3 = if pa3 < MMIO_WINDOW_START {
            PAGE_2M_RAM
        } else {
            PAGE_2M_MMIO
        };
        seg[pd3_off + idx..pd3_off + idx + 8].copy_from_slice(&(pa3 | flags3).to_le_bytes());

        let e4 = (0x1_0000_0000u64 + i * (2 * 1024 * 1024)) | PAGE_2M_RAM;
        seg[pd4_off + idx..pd4_off + idx + 8].copy_from_slice(&e4.to_le_bytes());
    }
}

fn emit_mov_r64_imm64(code: &mut Vec<u8>, reg_op: u8, val: u64) {
    code.extend_from_slice(&[0x48, reg_op]);
    code.extend_from_slice(&val.to_le_bytes());
}

fn emit_mov_m32_rcx_disp_imm32(code: &mut Vec<u8>, disp: u32, val: u32) {
    code.extend_from_slice(&[0xc7, 0x81]);
    code.extend_from_slice(&disp.to_le_bytes());
    code.extend_from_slice(&val.to_le_bytes());
}

fn emit_serial_imm(code: &mut Vec<u8>, byte: u8) {
    code.extend_from_slice(&[0x66, 0xba, 0xf8, 0x03]); // mov dx, 0x3f8
    code.extend_from_slice(&[0xb0, byte]); // mov al, byte
    code.push(0xee); // out dx, al
}

fn build_sibling_isolation_guest() -> Vec<u8> {
    let mut seg = vec![0u8; 0x9000];
    let pml4_off = 0x4000usize;
    write_extended_page_tables(&mut seg, pml4_off);

    // Virtio-console RX queue structures at 0x10_1000.
    let desc_off = 0x1000usize;
    let avail_off = 0x1100usize;
    let used_off = 0x1200usize;
    let rx_buf_off = 0x1300usize;
    let desc_addr = SEG_BASE + desc_off as u64;
    let avail_addr = SEG_BASE + avail_off as u64;
    let used_addr = SEG_BASE + used_off as u64;
    let rx_buf_addr = SEG_BASE + rx_buf_off as u64;

    // Pre-populate RX descriptor 0 (writable, 16 bytes) and avail.idx = 1.
    seg[desc_off..desc_off + 8].copy_from_slice(&rx_buf_addr.to_le_bytes());
    seg[desc_off + 8..desc_off + 12].copy_from_slice(&16u32.to_le_bytes());
    seg[desc_off + 12..desc_off + 14].copy_from_slice(&2u16.to_le_bytes()); // VIRTQ_DESC_F_WRITE
    seg[avail_off + 2..avail_off + 4].copy_from_slice(&1u16.to_le_bytes()); // avail.idx = 1
    seg[avail_off + 4..avail_off + 6].copy_from_slice(&0u16.to_le_bytes()); // avail.ring[0] = 0

    let console_base = virtio_mmio_addr(0).expect("console mmio").raw();
    let mut code = Vec::new();
    // Switch CR3 to extended page tables covering 0xd000_0000 MMIO.
    emit_mov_r64_imm64(&mut code, 0xb8, SEG_BASE + pml4_off as u64);
    code.extend_from_slice(&[0x0f, 0x22, 0xd8]); // mov cr3, rax

    // Write initial target & sentinel patterns before snapshot.
    emit_mov_r64_imm64(&mut code, 0xbe, TARGET_ADDR);
    emit_mov_r64_imm64(&mut code, 0xb8, 0x1111_2222_3333_4444);
    code.extend_from_slice(&[0x48, 0x89, 0x06]); // mov [rsi], rax
    emit_mov_r64_imm64(&mut code, 0xbe, SENTINEL_ADDR);
    emit_mov_r64_imm64(&mut code, 0xb8, 0xaaaa_bbbb_cccc_dddd);
    code.extend_from_slice(&[0x48, 0x89, 0x06]); // mov [rsi], rax

    // Activate virtio-mmio console RX queue 0 (polling, no interrupts).
    emit_mov_r64_imm64(&mut code, 0xb9, console_base);
    emit_mov_m32_rcx_disp_imm32(&mut code, 0x70, 1); // ACKNOWLEDGE
    emit_mov_m32_rcx_disp_imm32(&mut code, 0x70, 3); // | DRIVER
    emit_mov_m32_rcx_disp_imm32(&mut code, 0x24, 1); // DRIVER_FEATURES_SEL = 1
    emit_mov_m32_rcx_disp_imm32(&mut code, 0x20, 1); // VIRTIO_F_VERSION_1
    emit_mov_m32_rcx_disp_imm32(&mut code, 0x70, 11); // | FEATURES_OK
    emit_mov_m32_rcx_disp_imm32(&mut code, 0x30, 0); // QUEUE_SEL = 0 (RX)
    emit_mov_m32_rcx_disp_imm32(&mut code, 0x38, 2); // QUEUE_NUM = 2
    emit_mov_m32_rcx_disp_imm32(&mut code, 0x80, desc_addr as u32);
    emit_mov_m32_rcx_disp_imm32(&mut code, 0x84, (desc_addr >> 32) as u32);
    emit_mov_m32_rcx_disp_imm32(&mut code, 0x90, avail_addr as u32);
    emit_mov_m32_rcx_disp_imm32(&mut code, 0x94, (avail_addr >> 32) as u32);
    emit_mov_m32_rcx_disp_imm32(&mut code, 0xa0, used_addr as u32);
    emit_mov_m32_rcx_disp_imm32(&mut code, 0xa4, (used_addr >> 32) as u32);
    emit_mov_m32_rcx_disp_imm32(&mut code, 0x44, 1); // QUEUE_READY = 1
    emit_mov_m32_rcx_disp_imm32(&mut code, 0x70, 15); // | DRIVER_OK
    emit_mov_m32_rcx_disp_imm32(&mut code, 0x50, 0); // QUEUE_NOTIFY = 0

    // Signal ready to snapshot on serial 0x3f8.
    emit_serial_imm(&mut code, b'R');

    // Poll used.idx until host delivers a 1-byte command over console RX.
    emit_mov_r64_imm64(&mut code, 0xbb, used_addr + 2);
    code.extend_from_slice(&[0x66, 0x8b, 0x03]); // mov ax, [rbx]
    code.extend_from_slice(&[0x66, 0x85, 0xc0]); // test ax, ax
    code.extend_from_slice(&[0x74, 0xf8]); // jz -8

    // Read command byte, compose 64-bit value, write to TARGET_ADDR, read back, emit.
    emit_mov_r64_imm64(&mut code, 0xbf, rx_buf_addr);
    code.extend_from_slice(&[0x0f, 0xb6, 0x07]); // movzx eax, byte ptr [rdi]
    emit_mov_r64_imm64(&mut code, 0xba, 0x5544_3322_1100_0000);
    code.extend_from_slice(&[0x48, 0x09, 0xd0]); // or rax, rdx
    emit_mov_r64_imm64(&mut code, 0xbe, TARGET_ADDR);
    code.extend_from_slice(&[0x48, 0x89, 0x06]); // mov [rsi], rax
    code.extend_from_slice(&[0x48, 0x8b, 0x06]); // mov rax, [rsi]
    code.extend_from_slice(&[0x88, 0xc3]); // mov bl, al
    emit_serial_imm(&mut code, b'D');
    code.extend_from_slice(&[0x88, 0xd8]); // mov al, bl
    code.push(0xee); // out dx, al
    code.extend_from_slice(&[0xeb, 0xfe]); // jmp -2

    seg[..code.len()].copy_from_slice(&code);
    build_single_seg_elf(SEG_BASE, SEG_BASE, &seg)
}

fn build_two_region_guest() -> Vec<u8> {
    let mut seg = vec![0u8; 0x9000];
    let pml4_off = 0x4000usize;
    write_extended_page_tables(&mut seg, pml4_off);

    let mut code = Vec::new();
    // Switch CR3 to extended page tables covering 0xcfff_f000 and 0x1_0000_0000.
    emit_mov_r64_imm64(&mut code, 0xb8, SEG_BASE + pml4_off as u64);
    code.extend_from_slice(&[0x0f, 0x22, 0xd8]); // mov cr3, rax

    emit_serial_imm(&mut code, b'R');

    // Spin on trigger byte at SEG_BASE + TRIGGER_OFF until non-zero.
    emit_mov_r64_imm64(&mut code, 0xbb, SEG_BASE + TRIGGER_OFF as u64);
    code.extend_from_slice(&[0x8a, 0x03]); // mov al, [rbx]
    code.extend_from_slice(&[0x84, 0xc0]); // test al, al
    code.extend_from_slice(&[0x74, 0xfa]); // jz -6

    // Read last page of region 0 (0xcfff_f000) and emit on 0x3f8.
    emit_mov_r64_imm64(&mut code, 0xbe, MMIO_WINDOW_START - 0x1000);
    code.extend_from_slice(&[0x66, 0xba, 0xf8, 0x03]); // mov dx, 0x3f8
    code.extend_from_slice(&[0x8a, 0x06]); // mov al, [rsi]
    code.push(0xee); // out dx, al

    // Read first page of region 1 (0x1_0000_0000) and emit on 0x3f8.
    emit_mov_r64_imm64(&mut code, 0xbe, HIGH_RAM_START.raw());
    code.extend_from_slice(&[0x8a, 0x06]); // mov al, [rsi]
    code.push(0xee); // out dx, al

    // Write a 64-bit value into region 1 at 0x1_0000_1000.
    emit_mov_r64_imm64(&mut code, 0xbe, HIGH_RAM_START.raw() + 0x1000);
    emit_mov_r64_imm64(&mut code, 0xb8, 0x7766_5544_3322_1100);
    code.extend_from_slice(&[0x48, 0x89, 0x06]); // mov [rsi], rax

    emit_serial_imm(&mut code, b'!');
    code.extend_from_slice(&[0xeb, 0xfe]); // jmp -2

    seg[..code.len()].copy_from_slice(&code);
    build_single_seg_elf(SEG_BASE, SEG_BASE, &seg)
}

#[test]
fn mapped_restore_isolates_siblings_preserves_image_and_matches_reader() {
    if !require_kvm() {
        return;
    }
    let tmp = temp_dir("siblings");
    let img_path = tmp.path().join("ram.img");

    let elf = build_sibling_isolation_guest();
    let mut orig = StopOnDrop(
        X86_64Machine::start(make_cfg(MIN_RAM_BYTES), &mut Cursor::new(&elf))
            .expect("start original guest"),
    );
    assert!(
        orig.0.wait_serial(b"R", Instant::now() + DEADLINE),
        "original guest did not reach ready marker"
    );
    orig.0.pause().expect("pause original guest");
    let state = orig.0.save_state().expect("save_state");
    {
        let mut img_file = File::create(&img_path).expect("create ram.img");
        orig.0.save_ram(&mut img_file).expect("save_ram to file");
        img_file.flush().expect("flush ram.img");
    }
    assert_eq!(orig.0.stop(), MachineExit::Stopped);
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
    let mut mach_a = StopOnDrop(
        X86_64Machine::restore_mapped(make_cfg(MIN_RAM_BYTES), &state, &whole_piece)
            .expect("restore_mapped A")
            .start()
            .expect("start A"),
    );
    let mut mach_b = StopOnDrop(
        X86_64Machine::restore_mapped(make_cfg(MIN_RAM_BYTES), &state, &whole_piece)
            .expect("restore_mapped B")
            .start()
            .expect("start B"),
    );

    assert_eq!(mach_a.0.write_console_input(b"A"), 1);
    assert_eq!(mach_b.0.write_console_input(b"B"), 1);
    assert!(
        mach_a.0.wait_serial(b"DA", Instant::now() + DEADLINE),
        "machine A did not emit read-back byte"
    );
    assert!(
        mach_b.0.wait_serial(b"DB", Instant::now() + DEADLINE),
        "machine B did not emit read-back byte"
    );

    mach_a.0.pause().expect("pause A");
    mach_b.0.pause().expect("pause B");

    let mut val_a = [0u8; 8];
    let mut val_b = [0u8; 8];
    mach_a
        .0
        .read_guest_memory(GuestAddress(TARGET_ADDR), &mut val_a)
        .expect("read A target");
    mach_b
        .0
        .read_guest_memory(GuestAddress(TARGET_ADDR), &mut val_b)
        .expect("read B target");
    assert_eq!(
        u64::from_le_bytes(val_a),
        0x5544_3322_1100_0000 | u64::from(b'A')
    );
    assert_eq!(
        u64::from_le_bytes(val_b),
        0x5544_3322_1100_0000 | u64::from(b'B')
    );

    // Save RAM of A after its write and verify it reflects A's write and matches original elsewhere.
    let mut saved_a = Vec::new();
    mach_a.0.save_ram(&mut saved_a).expect("save_ram of A");
    assert_eq!(saved_a.len() as u64, MIN_RAM_BYTES);
    let target_off = TARGET_ADDR as usize;
    assert_eq!(
        &saved_a[target_off..target_off + 8],
        &(0x5544_3322_1100_0000u64 | u64::from(b'A')).to_le_bytes()
    );
    let sentinel_off = SENTINEL_ADDR as usize;
    assert_eq!(
        &saved_a[sentinel_off..sentinel_off + 8],
        &original_bytes[sentinel_off..sentinel_off + 8]
    );
    assert_eq!(
        &saved_a[SEG_BASE as usize..SEG_BASE as usize + 64],
        &original_bytes[SEG_BASE as usize..SEG_BASE as usize + 64]
    );

    assert_eq!(mach_a.0.stop(), MachineExit::Stopped);
    assert_eq!(mach_b.0.stop(), MachineExit::Stopped);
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
    let mut mach_reader = StopOnDrop(
        X86_64Machine::restore(make_cfg(MIN_RAM_BYTES), &state, &mut reader_file)
            .expect("reader restore")
            .start()
            .expect("start reader"),
    );
    let mut mach_mapped = StopOnDrop(
        X86_64Machine::restore_mapped(make_cfg(MIN_RAM_BYTES), &state, &whole_piece)
            .expect("mapped restore")
            .start()
            .expect("start mapped"),
    );
    assert_eq!(mach_reader.0.write_console_input(b"Z"), 1);
    assert_eq!(mach_mapped.0.write_console_input(b"Z"), 1);
    assert!(mach_reader.0.wait_serial(b"DZ", Instant::now() + DEADLINE));
    assert!(mach_mapped.0.wait_serial(b"DZ", Instant::now() + DEADLINE));
    mach_reader.0.pause().expect("pause reader");
    mach_mapped.0.pause().expect("pause mapped");
    let mut r_val = [0u8; 8];
    let mut m_val = [0u8; 8];
    mach_reader
        .0
        .read_guest_memory(GuestAddress(TARGET_ADDR), &mut r_val)
        .expect("read reader target");
    mach_mapped
        .0
        .read_guest_memory(GuestAddress(TARGET_ADDR), &mut m_val)
        .expect("read mapped target");
    assert_eq!(r_val, m_val);
    assert_eq!(mach_reader.0.stop(), MachineExit::Stopped);
    assert_eq!(mach_mapped.0.stop(), MachineExit::Stopped);
}

#[test]
fn mapped_restore_spans_two_regions_over_sparse_image() {
    if !require_kvm() {
        return;
    }
    let ram_bytes = MMIO_WINDOW_START + RAM_ALIGN;
    let tmp = temp_dir("two-regions");
    let img_path = tmp.path().join("sparse.img");

    let elf = build_two_region_guest();
    let mut orig = StopOnDrop(
        X86_64Machine::start(make_cfg(ram_bytes), &mut Cursor::new(&elf))
            .expect("start two-region guest"),
    );
    assert!(
        orig.0.wait_serial(b"R", Instant::now() + DEADLINE),
        "two-region guest did not reach ready marker"
    );
    orig.0.pause().expect("pause two-region guest");
    let state = orig.0.save_state().expect("save_state two-region");

    // Build a sparse image covering low boot/code pages plus boundary pages in both regions.
    let mut low_head = vec![0u8; 0x12_0000];
    orig.0
        .read_guest_memory(GuestAddress(0), &mut low_head)
        .expect("read low head");
    low_head[SEG_BASE as usize + TRIGGER_OFF] = 1;
    assert_eq!(orig.0.stop(), MachineExit::Stopped);
    drop(orig);

    {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&img_path)
            .expect("create sparse.img");
        f.set_len(ram_bytes).expect("set_len sparse.img");
        f.seek(SeekFrom::Start(0)).expect("seek 0");
        f.write_all(&low_head).expect("write low head");
        // Last page of region 0 (GPA 0xcfff_f000 == image offset 0xcfff_f000).
        f.seek(SeekFrom::Start(MMIO_WINDOW_START - 0x1000))
            .expect("seek region 0 end");
        f.write_all(b"L").expect("write region 0 marker");
        // First page of region 1 (GPA 0x1_0000_0000 == image offset 0xd000_0000).
        f.seek(SeekFrom::Start(MMIO_WINDOW_START))
            .expect("seek region 1 start");
        f.write_all(b"H").expect("write region 1 marker");
        f.flush().expect("flush sparse.img");
    }

    let img_fd = File::open(&img_path).expect("open sparse.img ro");
    let piece = [RamPiece {
        image_offset: 0,
        file: img_fd.as_fd(),
        file_offset: 0,
        len: ram_bytes,
    }];
    let mut restored = StopOnDrop(
        X86_64Machine::restore_mapped(make_cfg(ram_bytes), &state, &piece)
            .expect("restore_mapped two-region")
            .start()
            .expect("start two-region restored"),
    );
    assert!(
        restored.0.wait_serial(b"LH!", Instant::now() + DEADLINE),
        "two-region restored guest did not read both regions (serial={:?})",
        String::from_utf8_lossy(&restored.0.serial_output().snapshot())
    );
    restored.0.pause().expect("pause restored two-region");
    let mut high_val = [0u8; 8];
    restored
        .0
        .read_guest_memory(GuestAddress(HIGH_RAM_START.raw() + 0x1000), &mut high_val)
        .expect("read region 1 write");
    assert_eq!(u64::from_le_bytes(high_val), 0x7766_5544_3322_1100);
    assert_eq!(restored.0.stop(), MachineExit::Stopped);
    drop(restored);

    // Confirm the sparse file at region 1's written page (image offset 0xd000_1000) stayed zero.
    let mut verify = File::open(&img_path).expect("re-open sparse.img");
    verify
        .seek(SeekFrom::Start(MMIO_WINDOW_START + 0x1000))
        .expect("seek verify");
    let mut disk_bytes = [0xffu8; 8];
    std::io::Read::read_exact(&mut verify, &mut disk_bytes).expect("read disk bytes");
    assert_eq!(disk_bytes, [0u8; 8]);
}

#[test]
fn mapped_restore_refuses_invalid_pieces_before_mapping() {
    if !require_kvm() {
        return;
    }
    let ps = dirty_page_bytes();
    let tmp = temp_dir("refusals");
    let small_path = tmp.path().join("small.img");
    {
        let f = File::create(&small_path).expect("create small.img");
        f.set_len(4 * ps).expect("set_len small.img");
    }
    let small_fd = File::open(&small_path).expect("open small.img");
    let dir_fd = File::open(tmp.path()).expect("open dir");

    // Obtain a valid saved state blob so piece validation itself is exercised.
    let elf = build_two_region_guest();
    let mut orig = StopOnDrop(
        X86_64Machine::start(make_cfg(MIN_RAM_BYTES), &mut Cursor::new(&elf))
            .expect("start guest for state"),
    );
    assert!(orig.0.wait_serial(b"R", Instant::now() + DEADLINE));
    orig.0.pause().expect("pause");
    let state = orig.0.save_state().expect("save_state");
    assert_eq!(orig.0.stop(), MachineExit::Stopped);
    drop(orig);

    assert_eq!(
        X86_64Machine::restore_mapped(
            make_cfg(MIN_RAM_BYTES),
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
        X86_64Machine::restore_mapped(
            make_cfg(MIN_RAM_BYTES),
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
        X86_64Machine::restore_mapped(
            make_cfg(MIN_RAM_BYTES),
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
        X86_64Machine::restore_mapped(
            make_cfg(MIN_RAM_BYTES),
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
        X86_64Machine::restore_mapped(
            make_cfg(MIN_RAM_BYTES),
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
        X86_64Machine::restore_mapped(
            make_cfg(MIN_RAM_BYTES),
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
        X86_64Machine::restore_mapped(
            make_cfg(MIN_RAM_BYTES),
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
        X86_64Machine::restore_mapped(
            make_cfg(MIN_RAM_BYTES),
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
}
