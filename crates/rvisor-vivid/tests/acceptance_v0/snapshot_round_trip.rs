use std::io::Cursor;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_vivid::block::{VIRTIO_BLK_S_OK, VIRTIO_BLK_T_IN};
use rvisor_vivid::console;
use rvisor_vivid::mmio::{
    INTERRUPT_VRING, REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL, REG_INTERRUPT_ACK,
    REG_INTERRUPT_STATUS, REG_QUEUE_DESC_HIGH, REG_QUEUE_DESC_LOW, REG_QUEUE_DEVICE_HIGH,
    REG_QUEUE_DEVICE_LOW, REG_QUEUE_DRIVER_HIGH, REG_QUEUE_DRIVER_LOW, REG_QUEUE_NOTIFY,
    REG_QUEUE_NUM, REG_QUEUE_READY, REG_QUEUE_SEL, REG_STATUS, STATUS_ACKNOWLEDGE, STATUS_DRIVER,
    STATUS_DRIVER_OK, STATUS_FEATURES_OK,
};
use rvisor_vivid::queue::{VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE};
use rvisor_vivid::x86_64::layout::{IOAPIC_ADDR, LAPIC_ADDR, virtio_mmio_addr};
use rvisor_vivid::x86_64::{ConsoleConfig, MachineConfig, MachineExit, X86_64Machine};

use crate::helpers::encode_blk_hdr;
use crate::x86_helpers::*;

pub(crate) struct SnapshotRoundTripGuest {
    pub(crate) elf: Vec<u8>,
    pub(crate) disk: Arc<Vec<u8>>,
    pub(crate) sector_sums: Vec<u64>,
    pub(crate) bsp_counter_addr: u64,
    pub(crate) ap_counter_addr: u64,
    pub(crate) blk_irq_count_addr: u64,
    pub(crate) con_irq_count_addr: u64,
    pub(crate) blk_reads_done_addr: u64,
    pub(crate) pending_irq_armed_addr: u64,
}

fn emit_hex_nibbles(code: &mut Asm64, count: u64) {
    // Formats top `count` nibbles of `rcx` into `[rdi..]` using `r15 = HEX_LUT_ADDR`.
    code.mov_rdx_imm64(count);
    let loop_pos = code.pos();
    code.push(&[0x48, 0xc1, 0xc1, 0x04]); // rol rcx, 4
    code.push(&[0x48, 0x89, 0xcb]); // mov rbx, rcx
    code.push(&[0x48, 0x83, 0xe3, 0x0f]); // and rbx, 0x0f
    code.push(&[0x41, 0x8a, 0x04, 0x1f]); // mov al, [r15 + rbx]
    code.push(&[0x88, 0x07]); // mov [rdi], al
    code.push(&[0x48, 0xff, 0xc7]); // inc rdi
    code.push(&[0x48, 0xff, 0xca]); // dec rdx
    code.jne_back(loop_pos);
}

pub(crate) fn build_snapshot_round_trip_guest_elf(
    con_base: u64,
    con_irq_line: u32,
    blk_base: u64,
    blk_irq_line: u32,
    num_sectors: usize,
) -> SnapshotRoundTripGuest {
    assert!(num_sectors.is_power_of_two() && num_sectors <= 32);
    let sector_mask = (num_sectors - 1) as u8;

    const Q_SIZE: u16 = 16;
    const BLK_IRQ_VECTOR: u8 = 0x40;
    const CON_IRQ_VECTOR: u8 = 0x41;

    const AP_CODE_ADDR: u64 = 0x1_0000;
    const AP_COUNTER_ADDR: u64 = AP_CODE_ADDR + 0x10;

    const SEG_BASE: u64 = 0x20_0000;
    const SEG_LEN: usize = 0x1_4000;
    const CODE_OFF: usize = 0x0000;
    const BLK_ISR_OFF: usize = 0x1000;
    const CON_ISR_OFF: usize = 0x1800;
    const PML4_OFF: usize = 0x2000;
    const PDPT_OFF: usize = 0x3000;
    const PD0_OFF: usize = 0x4000;
    const PD3_OFF: usize = 0x5000;
    const IDT_OFF: usize = 0x6000;
    const DATA_OFF: usize = 0x7000;
    const BLK_DESC_OFF: usize = 0x8000;
    const BLK_AVAIL_OFF: usize = 0x9000;
    const BLK_USED_OFF: usize = 0xa000;
    const CON_RX_DESC_OFF: usize = 0xb000;
    const CON_RX_AVAIL_OFF: usize = 0xc000;
    const CON_RX_USED_OFF: usize = 0xd000;
    const CON_TX_DESC_OFF: usize = 0xe000;
    const CON_TX_AVAIL_OFF: usize = 0xf000;
    const CON_TX_USED_OFF: usize = 0x1_0000;
    const BLK_DATA_OFF: usize = 0x1_1000;

    const CODE_ADDR: u64 = SEG_BASE + CODE_OFF as u64;
    const BLK_ISR_ADDR: u64 = SEG_BASE + BLK_ISR_OFF as u64;
    const CON_ISR_ADDR: u64 = SEG_BASE + CON_ISR_OFF as u64;
    const PML4_ADDR: u64 = SEG_BASE + PML4_OFF as u64;
    const IDT_ADDR: u64 = SEG_BASE + IDT_OFF as u64;
    const IDTR_ADDR: u64 = SEG_BASE + DATA_OFF as u64;
    const BSP_COUNTER_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x10;
    const BLK_IRQ_COUNT_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x18;
    const CON_IRQ_COUNT_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x20;
    const BLK_READS_DONE_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x28;
    const PENDING_IRQ_ARMED_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x30;
    const SEQ_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x38;
    const HEX_LUT_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x40;
    const CON_TX_BUF_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x50;
    const CON_RX_BUF_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x60;
    const BLK_HDR_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x80;
    const BLK_STATUS_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x90;
    const EXPECTED_SUMS_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x100;

    const BLK_DESC_ADDR: u64 = SEG_BASE + BLK_DESC_OFF as u64;
    const BLK_AVAIL_ADDR: u64 = SEG_BASE + BLK_AVAIL_OFF as u64;
    const BLK_USED_ADDR: u64 = SEG_BASE + BLK_USED_OFF as u64;
    const CON_RX_DESC_ADDR: u64 = SEG_BASE + CON_RX_DESC_OFF as u64;
    const CON_RX_AVAIL_ADDR: u64 = SEG_BASE + CON_RX_AVAIL_OFF as u64;
    const CON_RX_USED_ADDR: u64 = SEG_BASE + CON_RX_USED_OFF as u64;
    const CON_TX_DESC_ADDR: u64 = SEG_BASE + CON_TX_DESC_OFF as u64;
    const CON_TX_AVAIL_ADDR: u64 = SEG_BASE + CON_TX_AVAIL_OFF as u64;
    const CON_TX_USED_ADDR: u64 = SEG_BASE + CON_TX_USED_OFF as u64;
    const BLK_DATA_ADDR: u64 = SEG_BASE + BLK_DATA_OFF as u64;

    let lapic_base = u64::from(LAPIC_ADDR);
    let ioapic_base = u64::from(IOAPIC_ADDR);
    let disk = make_pattern_disk(num_sectors);
    let sector_sums: Vec<u64> = (0..num_sectors)
        .map(|s| sector_sum64(&disk[s * 512..(s + 1) * 512]))
        .collect();

    let mut seg = vec![0u8; SEG_LEN];
    init_identity_page_tables(&mut seg, PML4_OFF, PDPT_OFF, PD0_OFF, PD3_OFF, SEG_BASE);
    install_idt_gate(
        &mut seg,
        IDT_OFF,
        DATA_OFF,
        IDT_ADDR,
        BLK_IRQ_VECTOR,
        BLK_ISR_ADDR,
    );
    install_idt_gate(
        &mut seg,
        IDT_OFF,
        DATA_OFF,
        IDT_ADDR,
        CON_IRQ_VECTOR,
        CON_ISR_ADDR,
    );

    seg[DATA_OFF + 0x40..DATA_OFF + 0x50].copy_from_slice(b"0123456789abcdef");
    for (i, &sum) in sector_sums.iter().enumerate() {
        let off = DATA_OFF + 0x100 + i * 8;
        seg[off..off + 8].copy_from_slice(&sum.to_le_bytes());
    }

    // Static block descriptor chain 0 -> 1 -> 2.
    write_vq_desc(
        &mut seg,
        BLK_DESC_OFF,
        0,
        BLK_HDR_ADDR,
        16,
        VIRTQ_DESC_F_NEXT,
        1,
    );
    write_vq_desc(
        &mut seg,
        BLK_DESC_OFF,
        1,
        BLK_DATA_ADDR,
        512,
        VIRTQ_DESC_F_WRITE | VIRTQ_DESC_F_NEXT,
        2,
    );
    write_vq_desc(
        &mut seg,
        BLK_DESC_OFF,
        2,
        BLK_STATUS_ADDR,
        1,
        VIRTQ_DESC_F_WRITE,
        0,
    );
    seg[DATA_OFF + 0x80..DATA_OFF + 0x90].copy_from_slice(&encode_blk_hdr(VIRTIO_BLK_T_IN, 0));
    seg[DATA_OFF + 0x90] = 0xff;
    // Pre-populate block avail slot 0 for Phase 1 probe read.
    seg[BLK_AVAIL_OFF + 4..BLK_AVAIL_OFF + 6].copy_from_slice(&0u16.to_le_bytes());
    seg[BLK_AVAIL_OFF + 2..BLK_AVAIL_OFF + 4].copy_from_slice(&1u16.to_le_bytes());

    // Static console RX descriptor 0 (pre-posted in RX avail ring) and TX descriptor 0 (16B).
    write_vq_desc(
        &mut seg,
        CON_RX_DESC_OFF,
        0,
        CON_RX_BUF_ADDR,
        16,
        VIRTQ_DESC_F_WRITE,
        0,
    );
    seg[CON_RX_AVAIL_OFF + 4..CON_RX_AVAIL_OFF + 6].copy_from_slice(&0u16.to_le_bytes());
    seg[CON_RX_AVAIL_OFF + 2..CON_RX_AVAIL_OFF + 4].copy_from_slice(&1u16.to_le_bytes());

    write_vq_desc(&mut seg, CON_TX_DESC_OFF, 0, CON_TX_BUF_ADDR, 16, 0, 0);

    // Block ISR (vector 0x40): ACK virtio-blk IRQ, increment BLK_IRQ_COUNT_ADDR, LAPIC EOI.
    let mut blk_isr = Asm64::new();
    blk_isr.push(&[0x50, 0x51, 0x52]); // push rax; push rcx; push rdx
    blk_isr.mov_rcx_imm64(blk_base);
    blk_isr.mov_eax_m32_rcx_disp(REG_INTERRUPT_STATUS as u32);
    blk_isr.mov_m32_rcx_disp_eax(REG_INTERRUPT_ACK as u32);
    blk_isr.mov_rdx_imm64(BLK_IRQ_COUNT_ADDR);
    blk_isr.inc_m64_rdx();
    blk_isr.mov_rax_imm64(lapic_base);
    blk_isr.mov_m32_rax_disp_imm32(0xb0, 0);
    blk_isr.push(&[0x5a, 0x59, 0x58, 0x48, 0xcf]); // pop rdx; pop rcx; pop rax; iretq
    assert!(blk_isr.0.len() <= 0x800);
    seg[BLK_ISR_OFF..BLK_ISR_OFF + blk_isr.0.len()].copy_from_slice(&blk_isr.0);

    // Console ISR (vector 0x41): ACK virtio-console IRQ, increment CON_IRQ_COUNT_ADDR, EOI.
    let mut con_isr = Asm64::new();
    con_isr.push(&[0x50, 0x51, 0x52]);
    con_isr.mov_rcx_imm64(con_base);
    con_isr.mov_eax_m32_rcx_disp(REG_INTERRUPT_STATUS as u32);
    con_isr.mov_m32_rcx_disp_eax(REG_INTERRUPT_ACK as u32);
    con_isr.mov_rdx_imm64(CON_IRQ_COUNT_ADDR);
    con_isr.inc_m64_rdx();
    con_isr.mov_rax_imm64(lapic_base);
    con_isr.mov_m32_rax_disp_imm32(0xb0, 0);
    con_isr.push(&[0x5a, 0x59, 0x58, 0x48, 0xcf]);
    assert!(con_isr.0.len() <= 0x800);
    seg[CON_ISR_OFF..CON_ISR_OFF + con_isr.0.len()].copy_from_slice(&con_isr.0);

    // BSP main code.
    let mut code = Asm64::new();
    code.emit_apic_and_ioapic_setup(
        PML4_ADDR,
        IDTR_ADDR,
        lapic_base,
        ioapic_base,
        blk_irq_line,
        BLK_IRQ_VECTOR,
    );
    // Also route console GSI in IOAPIC to CON_IRQ_VECTOR on APIC ID 0.
    let con_redtbl_lo = 0x10 + 2 * con_irq_line;
    let con_redtbl_hi = con_redtbl_lo + 1;
    code.mov_rax_imm64(ioapic_base);
    code.mov_m32_rax_disp_imm32(0x00, con_redtbl_hi);
    code.mov_m32_rax_disp_imm32(0x10, 0);
    code.mov_m32_rax_disp_imm32(0x00, con_redtbl_lo);
    code.mov_m32_rax_disp_imm32(0x10, u32::from(CON_IRQ_VECTOR));

    // Program non-default 8250 registers so serial state is exercised in snapshots.
    for (port, val) in [
        (0x3fbu16, 0x83u8),
        (0x3f8, 0x05),
        (0x3f9, 0x01),
        (0x3fb, 0x03),
        (0x3fa, 0x01),
        (0x3fc, 0x03),
        (0x3ff, 0x5a),
    ] {
        code.mov_dx_imm16(port);
        code.mov_al_imm8(val);
        code.out_dx_al();
    }

    // Start AP (vCPU 1) counter loop.
    code.emit_start_ap1_counter(lapic_base, AP_CODE_ADDR);

    // Bring up virtio-blk (queue 0).
    code.emit_virtio_blk_bringup(
        blk_base,
        u32::from(Q_SIZE),
        BLK_DESC_ADDR,
        BLK_AVAIL_ADDR,
        BLK_USED_ADDR,
    );

    // Bring up virtio-console (queue 0 RX + queue 1 TX).
    code.mov_rax_imm64(con_base);
    code.mov_m32_rax_disp_imm32(REG_STATUS as u32, 0);
    code.mov_m32_rax_disp_imm32(REG_STATUS as u32, STATUS_ACKNOWLEDGE);
    code.mov_m32_rax_disp_imm32(REG_STATUS as u32, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
    code.mov_m32_rax_disp_imm32(REG_DRIVER_FEATURES_SEL as u32, 0);
    code.mov_m32_rax_disp_imm32(REG_DRIVER_FEATURES as u32, 0);
    code.mov_m32_rax_disp_imm32(REG_DRIVER_FEATURES_SEL as u32, 1);
    code.mov_m32_rax_disp_imm32(REG_DRIVER_FEATURES as u32, 1);
    code.mov_m32_rax_disp_imm32(
        REG_STATUS as u32,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
    );
    code.mov_m32_rax_disp_imm32(REG_QUEUE_SEL as u32, 0);
    code.mov_m32_rax_disp_imm32(REG_QUEUE_NUM as u32, u32::from(Q_SIZE));
    code.mov_m32_rax_disp_imm32(REG_QUEUE_DESC_LOW as u32, CON_RX_DESC_ADDR as u32);
    code.mov_m32_rax_disp_imm32(REG_QUEUE_DESC_HIGH as u32, (CON_RX_DESC_ADDR >> 32) as u32);
    code.mov_m32_rax_disp_imm32(REG_QUEUE_DRIVER_LOW as u32, CON_RX_AVAIL_ADDR as u32);
    code.mov_m32_rax_disp_imm32(
        REG_QUEUE_DRIVER_HIGH as u32,
        (CON_RX_AVAIL_ADDR >> 32) as u32,
    );
    code.mov_m32_rax_disp_imm32(REG_QUEUE_DEVICE_LOW as u32, CON_RX_USED_ADDR as u32);
    code.mov_m32_rax_disp_imm32(
        REG_QUEUE_DEVICE_HIGH as u32,
        (CON_RX_USED_ADDR >> 32) as u32,
    );
    code.mov_m32_rax_disp_imm32(REG_QUEUE_READY as u32, 1);

    code.mov_m32_rax_disp_imm32(REG_QUEUE_SEL as u32, 1);
    code.mov_m32_rax_disp_imm32(REG_QUEUE_NUM as u32, u32::from(Q_SIZE));
    code.mov_m32_rax_disp_imm32(REG_QUEUE_DESC_LOW as u32, CON_TX_DESC_ADDR as u32);
    code.mov_m32_rax_disp_imm32(REG_QUEUE_DESC_HIGH as u32, (CON_TX_DESC_ADDR >> 32) as u32);
    code.mov_m32_rax_disp_imm32(REG_QUEUE_DRIVER_LOW as u32, CON_TX_AVAIL_ADDR as u32);
    code.mov_m32_rax_disp_imm32(
        REG_QUEUE_DRIVER_HIGH as u32,
        (CON_TX_AVAIL_ADDR >> 32) as u32,
    );
    code.mov_m32_rax_disp_imm32(REG_QUEUE_DEVICE_LOW as u32, CON_TX_USED_ADDR as u32);
    code.mov_m32_rax_disp_imm32(
        REG_QUEUE_DEVICE_HIGH as u32,
        (CON_TX_USED_ADDR >> 32) as u32,
    );
    code.mov_m32_rax_disp_imm32(REG_QUEUE_READY as u32, 1);
    code.mov_m32_rax_disp_imm32(
        REG_STATUS as u32,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
    );
    code.mov_m32_rax_disp_imm32(REG_QUEUE_NOTIFY as u32, 0);

    // Phase 1 (with IF=0): complete 1 block read, wait until LAPIC IRR bit 0x40 is set, ACK
    // virtio-blk InterruptStatus so only LAPIC IRR holds the pending IRQ, signal host via
    // PENDING_IRQ_ARMED_ADDR=1, and wait for host console RX byte before executing `sti`.
    code.mov_rax_imm64(blk_base);
    code.mov_m32_rax_disp_imm32(REG_QUEUE_NOTIFY as u32, 0);
    let wait_probe_blk = code.pos();
    code.mov_rax_imm64(BSP_COUNTER_ADDR);
    code.inc_m64_rax();
    code.mov_rax_imm64(BLK_USED_ADDR + 2);
    code.cmp_m16_rax_imm8(1);
    code.jne_back(wait_probe_blk);

    // Wait for LAPIC IRR[0x220] bit 0 (vector 0x40) to latch while IF == 0.
    code.mov_rcx_imm64(lapic_base);
    let wait_irr = code.pos();
    code.mov_eax_m32_rcx_disp(0x220);
    code.test_al_imm8(1);
    code.je_back(wait_irr);

    // Clear virtio-blk InterruptStatus while vector 0x40 remains pending in LAPIC IRR.
    code.mov_rcx_imm64(blk_base);
    code.mov_eax_m32_rcx_disp(REG_INTERRUPT_STATUS as u32);
    code.mov_m32_rcx_disp_eax(REG_INTERRUPT_ACK as u32);

    code.mov_rdx_imm64(PENDING_IRQ_ARMED_ADDR);
    code.mov_m64_rdx_imm32(1);

    // Spin incrementing BSP_COUNTER until host sends console RX byte after restore.
    let wait_go = code.pos();
    code.mov_rax_imm64(BSP_COUNTER_ADDR);
    code.inc_m64_rax();
    code.mov_rax_imm64(CON_RX_USED_ADDR + 2);
    code.cmp_m16_rax_imm8(1);
    code.jne_back(wait_go);

    // Enable interrupts: pending vector 0x40 from before the pause delivers immediately.
    code.push(&[0xfb]); // sti

    // Wait for the block ISR to have run once before any new request can raise the vector
    // again, so that an interrupt lost across the save leaves the guest here.
    let wait_saved_irq = code.pos();
    code.mov_rax_imm64(BSP_COUNTER_ADDR);
    code.inc_m64_rax();
    code.mov_rax_imm64(BLK_IRQ_COUNT_ADDR);
    code.cmp_m16_rax_imm8(0);
    code.je_back(wait_saved_irq);

    // Phase 2: continuous loop (IF=1) reading sectors, verifying disk bytes, and writing
    // self-describing 16-byte console records `XXXXXXXX:SSCCCC\n`.
    code.push(&[0x4d, 0x31, 0xe4]); // xor r12, r12  (seq = 0)
    code.push(&[0x49, 0xbd]);
    code.push(&1u64.to_le_bytes()); // mov r13, 1    (blk_avail_idx = 1)
    code.push(&[0x49, 0xbe]);
    code.push(&0u64.to_le_bytes()); // mov r14, 0    (con_tx_avail_idx = 0)
    code.push(&[0x49, 0xbf]);
    code.push(&HEX_LUT_ADDR.to_le_bytes()); // mov r15, HEX_LUT_ADDR

    let main_loop = code.pos();
    code.mov_rax_imm64(BSP_COUNTER_ADDR);
    code.inc_m64_rax();

    // Prepare virtio-blk read header for sector = seq & sector_mask.
    code.mov_rdx_imm64(BLK_HDR_ADDR);
    code.mov_m64_rdx_imm32(VIRTIO_BLK_T_IN);
    code.push(&[0x4c, 0x89, 0xe3]); // mov rbx, r12
    code.push(&[0x48, 0x83, 0xe3, sector_mask]); // and rbx, sector_mask
    code.mov_rdx_imm64(BLK_HDR_ADDR + 8);
    code.push(&[0x48, 0x89, 0x1a]); // mov [rdx], rbx
    code.mov_rdx_imm64(BLK_STATUS_ADDR);
    code.push(&[0xc6, 0x02, 0xff]); // mov byte ptr [rdx], 0xff

    // Submit block read descriptor 0 at slot (r13 & 15), increment r13, notify block.
    code.push(&[0x4c, 0x89, 0xe8]); // mov rax, r13
    code.push(&[0x48, 0x83, 0xe0, 0x0f]); // and rax, 15
    code.shl_rax_imm8(1);
    code.mov_rcx_imm64(BLK_AVAIL_ADDR + 4);
    code.add_rcx_rax();
    code.push(&[0x66, 0xc7, 0x01, 0x00, 0x00]); // mov word ptr [rcx], 0
    code.push(&[0x49, 0xff, 0xc5]); // inc r13
    code.push(&[0x4c, 0x89, 0xe8]); // mov rax, r13
    code.mov_rdx_imm64(BLK_AVAIL_ADDR + 2);
    code.mov_m16_rdx_ax();
    code.mov_rax_imm64(blk_base);
    code.mov_m32_rax_disp_imm32(REG_QUEUE_NOTIFY as u32, 0);

    // Wait for BLK_USED_IDX == r13 while incrementing BSP_COUNTER.
    let wait_blk = code.pos();
    code.mov_rax_imm64(BSP_COUNTER_ADDR);
    code.inc_m64_rax();
    code.mov_rcx_imm64(BLK_USED_ADDR + 2);
    code.mov_ax_m16_rcx();
    code.push(&[0x66, 0x44, 0x39, 0xe8]); // cmp ax, r13w
    code.jne_back(wait_blk);

    // Verify BLK_STATUS == VIRTIO_BLK_S_OK (0); triple-fault on mismatch.
    code.mov_rax_imm64(BLK_STATUS_ADDR);
    code.cmp_m8_rax_imm8(VIRTIO_BLK_S_OK);
    let status_ok = code.je_placeholder();
    code.push(&[0x0f, 0x0b]); // ud2
    let after_status = code.pos();
    code.patch(status_ok, after_status);

    // Compute wrapping sum of the 64 u64 words in BLK_DATA_ADDR and verify against table.
    code.push(&[0x48, 0x31, 0xc0]); // xor rax, rax
    code.mov_rsi_imm64(BLK_DATA_ADDR);
    code.mov_rcx_imm64(64);
    let sum_loop = code.pos();
    code.push(&[0x48, 0x03, 0x06]); // add rax, [rsi]
    code.push(&[0x48, 0x83, 0xc6, 0x08]); // add rsi, 8
    code.dec_rcx();
    code.jne_back(sum_loop);

    code.push(&[0x4c, 0x89, 0xe3]); // mov rbx, r12
    code.push(&[0x48, 0x83, 0xe3, sector_mask]); // and rbx, sector_mask
    code.push(&[0x48, 0xc1, 0xe3, 0x03]); // shl rbx, 3
    code.mov_rdx_imm64(EXPECTED_SUMS_ADDR);
    code.push(&[0x48, 0x3b, 0x04, 0x1a]); // cmp rax, [rdx + rbx]
    let sum_ok = code.je_placeholder();
    code.push(&[0x0f, 0x0b]); // ud2
    let after_sum = code.pos();
    code.patch(sum_ok, after_sum);

    // Save sum64 in rbp and increment BLK_READS_DONE_ADDR.
    code.push(&[0x48, 0x89, 0xc5]); // mov rbp, rax
    code.mov_rdx_imm64(BLK_READS_DONE_ADDR);
    code.inc_m64_rdx();

    // Format `XXXXXXXX:SSCCCC\n` (16 bytes) into CON_TX_BUF_ADDR.
    code.push(&[0x48, 0xbf]);
    code.push(&CON_TX_BUF_ADDR.to_le_bytes()); // mov rdi, CON_TX_BUF_ADDR
    code.push(&[0x4c, 0x89, 0xe1]); // mov rcx, r12
    code.push(&[0x48, 0xc1, 0xe1, 0x20]); // shl rcx, 32
    emit_hex_nibbles(&mut code, 8);
    code.push(&[0xc6, 0x07, b':']); // mov byte ptr [rdi], ':'
    code.push(&[0x48, 0xff, 0xc7]); // inc rdi
    code.push(&[0x4c, 0x89, 0xe1]); // mov rcx, r12
    code.push(&[0x48, 0x83, 0xe1, sector_mask]); // and rcx, sector_mask
    code.push(&[0x48, 0xc1, 0xe1, 0x38]); // shl rcx, 56
    emit_hex_nibbles(&mut code, 2);
    code.push(&[0x48, 0x89, 0xe9]); // mov rcx, rbp
    code.push(&[0x48, 0xc1, 0xe1, 0x30]); // shl rcx, 48
    emit_hex_nibbles(&mut code, 4);
    code.push(&[0xc6, 0x07, b'\n']); // mov byte ptr [rdi], '\n'

    // Submit console TX descriptor 0 at slot (r14 & 15), increment r14, notify queue 1.
    code.push(&[0x4c, 0x89, 0xf0]); // mov rax, r14
    code.push(&[0x48, 0x83, 0xe0, 0x0f]); // and rax, 15
    code.shl_rax_imm8(1);
    code.mov_rcx_imm64(CON_TX_AVAIL_ADDR + 4);
    code.add_rcx_rax();
    code.push(&[0x66, 0xc7, 0x01, 0x00, 0x00]); // mov word ptr [rcx], 0
    code.push(&[0x49, 0xff, 0xc6]); // inc r14
    code.push(&[0x4c, 0x89, 0xf0]); // mov rax, r14
    code.mov_rdx_imm64(CON_TX_AVAIL_ADDR + 2);
    code.mov_m16_rdx_ax();
    code.mov_rax_imm64(con_base);
    code.mov_m32_rax_disp_imm32(REG_QUEUE_NOTIFY as u32, 1);

    // Wait for CON_TX_USED_IDX == r14 while incrementing BSP_COUNTER.
    let wait_con = code.pos();
    code.mov_rax_imm64(BSP_COUNTER_ADDR);
    code.inc_m64_rax();
    code.mov_rcx_imm64(CON_TX_USED_ADDR + 2);
    code.mov_ax_m16_rcx();
    code.push(&[0x66, 0x44, 0x39, 0xf0]); // cmp ax, r14w
    code.jne_back(wait_con);

    // seq += 1; SEQ_ADDR = seq; repeat forever.
    code.push(&[0x49, 0xff, 0xc4]); // inc r12
    code.mov_rdx_imm64(SEQ_ADDR);
    code.push(&[0x4c, 0x89, 0x22]); // mov [rdx], r12
    code.jmp_back(main_loop);

    assert!(code.0.len() <= 0x1000, "code size {}", code.0.len());
    seg[CODE_OFF..CODE_OFF + code.0.len()].copy_from_slice(&code.0);

    let elf = build_elf64(
        CODE_ADDR,
        &[ElfPhdrSpec {
            p_offset: 0x200,
            p_paddr: SEG_BASE,
            p_filesz: seg.len() as u64,
            p_memsz: seg.len() as u64,
        }],
        &[(0x200, &seg)],
    );

    SnapshotRoundTripGuest {
        elf,
        disk: Arc::new(disk),
        sector_sums,
        bsp_counter_addr: BSP_COUNTER_ADDR,
        ap_counter_addr: AP_COUNTER_ADDR,
        blk_irq_count_addr: BLK_IRQ_COUNT_ADDR,
        con_irq_count_addr: CON_IRQ_COUNT_ADDR,
        blk_reads_done_addr: BLK_READS_DONE_ADDR,
        pending_irq_armed_addr: PENDING_IRQ_ARMED_ADDR,
    }
}

#[test]
fn snapshot_and_restore_round_trip_across_twenty_cuts() {
    let Some(con_irq_line) = query_irq_line(0) else {
        return;
    };
    let Some(blk_irq_line) = query_irq_line(1) else {
        return;
    };
    let con_base = virtio_mmio_addr(0).expect("console mmio").raw();
    let blk_base = virtio_mmio_addr(1).expect("block mmio").raw();

    const NUM_SECTORS: usize = 32;
    const CUTS: usize = 20;
    const RECORD_LEN: usize = 16;

    let guest = build_snapshot_round_trip_guest_elf(
        con_base,
        con_irq_line,
        blk_base,
        blk_irq_line,
        NUM_SECTORS,
    );

    let make_cfg = || MachineConfig {
        ram_bytes: MIN_RAM_BYTES,
        vcpus: 2,
        initrd: None,
        extra_cmdline: String::new(),
        console: ConsoleConfig {
            output_capacity: 4096,
            input_capacity: 4096,
            input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
        },
        root_disk: Some(make_block(&guest.disk, true, 16)),
        output_capacity: 1024 * 1024,
        agent_channel: None,
        extra: Default::default(),
    };

    let mut all_console_bytes: Vec<u8> = Vec::new();
    let mut ram_buf: Vec<u8> = Vec::with_capacity(MIN_RAM_BYTES as usize);

    // Cut 0: deterministic pending interrupt at pause (vector 0x40 in LAPIC IRR, IF=0,
    // virtio-blk InterruptStatus cleared to 0 so only restored LAPIC IRR can deliver it).
    let (state0, bsp_at_cut0, ap_at_cut0) = {
        let deadline = Instant::now() + FAULT_DEADLINE;
        let mut m = X86_64Machine::start(make_cfg(), &mut Cursor::new(guest.elf))
            .expect("start initial 2-vCPU guest");

        while read_guest_u64(&m, guest.pending_irq_armed_addr) == 0
            || read_guest_u64(&m, guest.ap_counter_addr) == 0
            || read_guest_u64(&m, guest.bsp_counter_addr) == 0
        {
            assert!(Instant::now() < deadline, "guest did not arm pending IRQ");
            thread::sleep(Duration::from_millis(1));
        }

        m.pause().expect("pause at pending IRQ");
        assert_eq!(
            read_guest_u64(&m, guest.blk_irq_count_addr),
            0,
            "block IRQ must still be pending (undelivered) at pause"
        );
        let bsp = read_guest_u64(&m, guest.bsp_counter_addr);
        let ap = read_guest_u64(&m, guest.ap_counter_addr);
        let st = m.save_state().expect("save_state at cut 0");
        ram_buf.clear();
        m.save_ram(&mut ram_buf).expect("save_ram at cut 0");
        assert_eq!(m.stop(), MachineExit::Stopped);
        (st, bsp, ap)
    };

    let mut machine = X86_64Machine::restore(make_cfg(), &state0, &mut Cursor::new(&ram_buf))
        .expect("restore from pending-IRQ cut")
        .start()
        .expect("start restored machine after cut 0");

    let deadline = Instant::now() + FAULT_DEADLINE;
    assert!(
        read_guest_u64(&machine, guest.bsp_counter_addr) >= bsp_at_cut0,
        "BSP counter regressed after cut 0"
    );
    assert!(
        read_guest_u64(&machine, guest.ap_counter_addr) >= ap_at_cut0,
        "AP counter regressed after cut 0"
    );
    // Release the guest's RX poll so it executes `sti`; pending vector 0x40 must deliver.
    assert_eq!(machine.write_console_input(b"G"), 1);
    // The guest issues no new block request until its block ISR has run, so this count can
    // only leave zero through the interrupt that was pending at the save.
    while read_guest_u64(&machine, guest.blk_irq_count_addr) == 0 {
        assert!(
            Instant::now() < deadline,
            "the block interrupt pending in the local APIC at the save was not delivered \
             after the restore (blk_reads={}, bsp={})",
            read_guest_u64(&machine, guest.blk_reads_done_addr),
            read_guest_u64(&machine, guest.bsp_counter_addr),
        );
        thread::sleep(Duration::from_millis(1));
    }
    while read_guest_u64(&machine, guest.blk_irq_count_addr) == 0
        || read_guest_u64(&machine, guest.con_irq_count_addr) == 0
        || read_guest_u64(&machine, guest.blk_reads_done_addr) < 2
        || machine.console_output().total_written() < (2 * RECORD_LEN) as u64
        || read_guest_u64(&machine, guest.bsp_counter_addr) <= bsp_at_cut0
        || read_guest_u64(&machine, guest.ap_counter_addr) <= ap_at_cut0
    {
        assert!(
            Instant::now() < deadline,
            "restored guest did not deliver pending IRQ and advance both vCPUs \
             (blk_irq={}, con_irq={}, blk_reads={}, console_bytes={}, bsp={}, ap={})",
            read_guest_u64(&machine, guest.blk_irq_count_addr),
            read_guest_u64(&machine, guest.con_irq_count_addr),
            read_guest_u64(&machine, guest.blk_reads_done_addr),
            machine.console_output().total_written(),
            read_guest_u64(&machine, guest.bsp_counter_addr),
            read_guest_u64(&machine, guest.ap_counter_addr),
        );
        thread::sleep(Duration::from_millis(1));
    }

    // Now perform 20 live cuts at 20 different arbitrary moments while interrupts are enabled,
    // both vCPUs are counting, block reads are looping, and console TX is streaming.
    let delays_ms: [u64; CUTS] = [0, 1, 2, 0, 3, 1, 4, 0, 2, 5, 1, 0, 3, 2, 1, 0, 4, 2, 1, 3];
    let min_records_before_cut: [u64; CUTS] =
        [1, 2, 1, 3, 1, 4, 2, 1, 5, 2, 1, 3, 2, 4, 1, 2, 3, 1, 2, 3];

    let mut last_bsp = bsp_at_cut0;
    let mut last_ap = ap_at_cut0;
    let mut last_blk_reads = 0u64;

    for cut in 0..CUTS {
        let cut_deadline = Instant::now() + FAULT_DEADLINE;
        let target_bytes = min_records_before_cut[cut] * RECORD_LEN as u64;
        while machine.console_output().total_written() < target_bytes
            || read_guest_u64(&machine, guest.bsp_counter_addr) <= last_bsp
            || read_guest_u64(&machine, guest.ap_counter_addr) <= last_ap
            || read_guest_u64(&machine, guest.blk_reads_done_addr) <= last_blk_reads
        {
            assert!(
                Instant::now() < cut_deadline,
                "guest stalled before cut {cut} (bsp={}, ap={}, blk_reads={}, console_bytes={})",
                read_guest_u64(&machine, guest.bsp_counter_addr),
                read_guest_u64(&machine, guest.ap_counter_addr),
                read_guest_u64(&machine, guest.blk_reads_done_addr),
                machine.console_output().total_written(),
            );
            thread::sleep(Duration::from_millis(1));
        }
        if delays_ms[cut] > 0 {
            thread::sleep(Duration::from_millis(delays_ms[cut]));
        }

        machine.pause().expect("pause before cut");
        let chunk = machine.console_output().snapshot();
        assert_eq!(
            machine.console_output().total_written(),
            chunk.len() as u64,
            "console capture buffer overflowed before cut {cut}"
        );
        all_console_bytes.extend_from_slice(&chunk);

        let paused_bsp = read_guest_u64(&machine, guest.bsp_counter_addr);
        let paused_ap = read_guest_u64(&machine, guest.ap_counter_addr);
        let paused_blk = read_guest_u64(&machine, guest.blk_reads_done_addr);
        assert!(
            paused_bsp > last_bsp,
            "cut {cut}: BSP counter did not advance ({paused_bsp} <= {last_bsp})"
        );
        assert!(
            paused_ap > last_ap,
            "cut {cut}: AP counter did not advance ({paused_ap} <= {last_ap})"
        );
        assert!(
            paused_blk > last_blk_reads,
            "cut {cut}: block reads did not advance ({paused_blk} <= {last_blk_reads})"
        );

        let state = machine.save_state().expect("save_state at cut");
        ram_buf.clear();
        machine.save_ram(&mut ram_buf).expect("save_ram at cut");
        assert_eq!(machine.stop(), MachineExit::Stopped);
        drop(machine);

        machine = X86_64Machine::restore(make_cfg(), &state, &mut Cursor::new(&ram_buf))
            .expect("restore at cut")
            .start()
            .expect("start restored machine at cut");

        // Immediately after restore, counters must never restart from zero or go backwards.
        let immediate_bsp = read_guest_u64(&machine, guest.bsp_counter_addr);
        let immediate_ap = read_guest_u64(&machine, guest.ap_counter_addr);
        let immediate_blk = read_guest_u64(&machine, guest.blk_reads_done_addr);
        assert!(
            immediate_bsp >= paused_bsp,
            "cut {cut}: BSP counter regressed ({immediate_bsp} < {paused_bsp})"
        );
        assert!(
            immediate_ap >= paused_ap,
            "cut {cut}: AP counter regressed ({immediate_ap} < {paused_ap})"
        );
        assert!(
            immediate_blk >= paused_blk,
            "cut {cut}: block reads regressed ({immediate_blk} < {paused_blk})"
        );

        last_bsp = paused_bsp;
        last_ap = paused_ap;
        last_blk_reads = paused_blk;
    }

    // Let the final restored machine run past the 20th cut, then pause and collect final bytes.
    let final_deadline = Instant::now() + FAULT_DEADLINE;
    while machine.console_output().total_written() < (3 * RECORD_LEN) as u64
        || read_guest_u64(&machine, guest.bsp_counter_addr) <= last_bsp
        || read_guest_u64(&machine, guest.ap_counter_addr) <= last_ap
        || read_guest_u64(&machine, guest.blk_reads_done_addr) <= last_blk_reads
    {
        assert!(
            Instant::now() < final_deadline,
            "guest stalled after 20th cut"
        );
        thread::sleep(Duration::from_millis(1));
    }
    machine.pause().expect("final pause");
    let final_chunk = machine.console_output().snapshot();
    assert_eq!(
        machine.console_output().total_written(),
        final_chunk.len() as u64,
        "final console capture buffer overflowed"
    );
    all_console_bytes.extend_from_slice(&final_chunk);
    assert!(read_guest_u64(&machine, guest.blk_irq_count_addr) > 1);
    assert!(read_guest_u64(&machine, guest.con_irq_count_addr) > 1);
    assert_eq!(machine.stop(), MachineExit::Stopped);

    // Verify every single console byte across all 20 cuts: exact self-describing sequence
    // with zero lost or duplicated bytes and every disk sector checksum matching.
    assert!(
        all_console_bytes.len() >= (CUTS + 3) * RECORD_LEN,
        "too few console bytes captured: {}",
        all_console_bytes.len()
    );
    assert_eq!(
        all_console_bytes.len() % RECORD_LEN,
        0,
        "concatenated console output length {} is not a multiple of {RECORD_LEN}",
        all_console_bytes.len()
    );
    let record_count = all_console_bytes.len() / RECORD_LEN;
    for seq in 0..record_count {
        let sec = seq % NUM_SECTORS;
        let chk = (guest.sector_sums[sec] & 0xffff) as u16;
        let expected = format!("{seq:08x}:{sec:02x}{chk:04x}\n");
        let actual = &all_console_bytes[seq * RECORD_LEN..(seq + 1) * RECORD_LEN];
        assert_eq!(
            actual,
            expected.as_bytes(),
            "console record {seq} mismatch across snapshot/restore cuts \
             (got {:?}, expected {:?})",
            String::from_utf8_lossy(actual),
            expected
        );
    }
}

struct UnackedBlkIrqGuest {
    elf: Vec<u8>,
    disk: Arc<Vec<u8>>,
    irq_count_addr: u64,
    armed_addr: u64,
    first_irq_status_addr: u64,
    armed_irq_status_addr: u64,
    lapic_irr_at_arm_addr: u64,
    lapic_isr_at_arm_addr: u64,
    second_irq_status_before_addr: u64,
    second_irq_status_after_addr: u64,
    second_acked_addr: u64,
}

fn build_unacked_blk_irq_guest_elf(blk_base: u64, blk_irq_line: u32) -> UnackedBlkIrqGuest {
    const Q_SIZE: u16 = 16;
    const IRQ_VECTOR: u8 = 0x40;

    const SEG_BASE: u64 = 0x20_0000;
    const SEG_LEN: usize = 0x0c000;
    const CODE_OFF: usize = 0x0000;
    const ISR_OFF: usize = 0x1000;
    const PML4_OFF: usize = 0x2000;
    const PDPT_OFF: usize = 0x3000;
    const PD0_OFF: usize = 0x4000;
    const PD3_OFF: usize = 0x5000;
    const IDT_OFF: usize = 0x6000;
    const DATA_OFF: usize = 0x7000;
    const VQ_DESC_OFF: usize = 0x8000;
    const VQ_AVAIL_OFF: usize = 0x9000;
    const VQ_USED_OFF: usize = 0xa000;
    const BLK_BUF_OFF: usize = 0xb000;

    const CODE_ADDR: u64 = SEG_BASE + CODE_OFF as u64;
    const ISR_ADDR: u64 = SEG_BASE + ISR_OFF as u64;
    const PML4_ADDR: u64 = SEG_BASE + PML4_OFF as u64;
    const IDT_ADDR: u64 = SEG_BASE + IDT_OFF as u64;
    const IDTR_ADDR: u64 = SEG_BASE + DATA_OFF as u64;
    const IRQ_COUNT_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x10;
    const ARMED_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x18;
    const FIRST_IRQ_STATUS_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x20;
    const ARMED_IRQ_STATUS_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x28;
    const LAPIC_IRR_AT_ARM_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x30;
    const LAPIC_ISR_AT_ARM_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x38;
    const SECOND_IRQ_STATUS_BEFORE_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x40;
    const SECOND_IRQ_STATUS_AFTER_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x48;
    const SECOND_ACKED_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x50;
    const VQ_DESC_ADDR: u64 = SEG_BASE + VQ_DESC_OFF as u64;
    const VQ_AVAIL_ADDR: u64 = SEG_BASE + VQ_AVAIL_OFF as u64;
    const VQ_USED_ADDR: u64 = SEG_BASE + VQ_USED_OFF as u64;
    const BLK_REQ_ADDR: u64 = SEG_BASE + BLK_BUF_OFF as u64;
    const BLK_STATUS_ADDR: u64 = SEG_BASE + BLK_BUF_OFF as u64 + 0x100;
    const BLK_DATA_ADDR: u64 = SEG_BASE + BLK_BUF_OFF as u64 + 0x200;

    let lapic_base = u64::from(LAPIC_ADDR);
    let ioapic_base = u64::from(IOAPIC_ADDR);
    let disk = make_pattern_disk(1);

    let mut seg = vec![0u8; SEG_LEN];
    init_identity_page_tables(&mut seg, PML4_OFF, PDPT_OFF, PD0_OFF, PD3_OFF, SEG_BASE);
    install_idt_gate(&mut seg, IDT_OFF, DATA_OFF, IDT_ADDR, IRQ_VECTOR, ISR_ADDR);

    // Pre-fill words checked for zero with a sentinel so unwritten slots fail loudly.
    for off in [0x30usize, 0x38, 0x48] {
        seg[DATA_OFF + off..DATA_OFF + off + 8].copy_from_slice(&u64::MAX.to_le_bytes());
    }

    write_vq_desc(
        &mut seg,
        VQ_DESC_OFF,
        0,
        BLK_REQ_ADDR,
        16,
        VIRTQ_DESC_F_NEXT,
        1,
    );
    write_vq_desc(
        &mut seg,
        VQ_DESC_OFF,
        1,
        BLK_DATA_ADDR,
        512,
        VIRTQ_DESC_F_WRITE | VIRTQ_DESC_F_NEXT,
        2,
    );
    write_vq_desc(
        &mut seg,
        VQ_DESC_OFF,
        2,
        BLK_STATUS_ADDR,
        1,
        VIRTQ_DESC_F_WRITE,
        0,
    );
    seg[VQ_AVAIL_OFF + 2..VQ_AVAIL_OFF + 4].copy_from_slice(&1u16.to_le_bytes());
    seg[VQ_AVAIL_OFF + 4..VQ_AVAIL_OFF + 6].copy_from_slice(&0u16.to_le_bytes());
    seg[BLK_BUF_OFF..BLK_BUF_OFF + 16].copy_from_slice(&encode_blk_hdr(VIRTIO_BLK_T_IN, 0));
    seg[BLK_BUF_OFF + 0x100] = 0xff;

    // First interrupt intentionally skips InterruptACK so InterruptStatus stays set after EOI.
    let mut isr = Asm64::new();
    isr.push(&[0x50, 0x51, 0x52]); // push rax; push rcx; push rdx
    isr.mov_rcx_imm64(blk_base);
    isr.mov_eax_m32_rcx_disp(REG_INTERRUPT_STATUS as u32);
    isr.mov_rdx_imm64(IRQ_COUNT_ADDR);
    isr.cmp_m64_rdx_imm8(0);
    let jne_later_irq = isr.jne_placeholder();

    isr.mov_rdx_imm64(FIRST_IRQ_STATUS_ADDR);
    isr.push(&[0x48, 0x89, 0x02]); // mov [rdx], rax
    isr.mov_rdx_imm64(IRQ_COUNT_ADDR);
    isr.inc_m64_rdx();
    let jmp_eoi = isr.jmp_placeholder();

    let later_irq_pos = isr.pos();
    isr.patch(jne_later_irq, later_irq_pos);
    isr.mov_rdx_imm64(SECOND_IRQ_STATUS_BEFORE_ADDR);
    isr.push(&[0x48, 0x89, 0x02]); // mov [rdx], rax
    isr.mov_m32_rcx_disp_eax(REG_INTERRUPT_ACK as u32);
    isr.mov_eax_m32_rcx_disp(REG_INTERRUPT_STATUS as u32);
    isr.mov_rdx_imm64(SECOND_IRQ_STATUS_AFTER_ADDR);
    isr.push(&[0x48, 0x89, 0x02]); // mov [rdx], rax
    isr.mov_rdx_imm64(SECOND_ACKED_ADDR);
    isr.inc_m64_rdx();
    isr.mov_rdx_imm64(IRQ_COUNT_ADDR);
    isr.inc_m64_rdx();

    let eoi_pos = isr.pos();
    isr.patch(jmp_eoi, eoi_pos);
    isr.mov_rax_imm64(lapic_base);
    isr.mov_m32_rax_disp_imm32(0xb0, 0);
    isr.push(&[0x5a, 0x59, 0x58, 0x48, 0xcf]); // pop rdx; pop rcx; pop rax; iretq
    assert!(isr.0.len() <= 0x1000);
    seg[ISR_OFF..ISR_OFF + isr.0.len()].copy_from_slice(&isr.0);

    let mut code = Asm64::new();
    code.emit_apic_and_ioapic_setup(
        PML4_ADDR,
        IDTR_ADDR,
        lapic_base,
        ioapic_base,
        blk_irq_line,
        IRQ_VECTOR,
    );
    code.emit_virtio_blk_bringup(
        blk_base,
        u32::from(Q_SIZE),
        VQ_DESC_ADDR,
        VQ_AVAIL_ADDR,
        VQ_USED_ADDR,
    );
    code.mov_m32_rax_disp_imm32(REG_QUEUE_NOTIFY as u32, 0);

    code.mov_rdx_imm64(IRQ_COUNT_ADDR);
    let wait_first_irq = code.pos();
    code.push(&[0xfa]); // cli
    code.cmp_m64_rdx_imm8(0);
    let jne_after_first = code.jne_placeholder();
    code.push(&[0xfb, 0xf4]); // sti; hlt
    code.jmp_back(wait_first_irq);
    let after_first = code.pos();
    code.patch(jne_after_first, after_first);

    // Snapshot InterruptStatus and LAPIC IRR/ISR while IF=0 right before signaling armed.
    code.mov_rcx_imm64(blk_base);
    code.mov_eax_m32_rcx_disp(REG_INTERRUPT_STATUS as u32);
    code.mov_rdx_imm64(ARMED_IRQ_STATUS_ADDR);
    code.push(&[0x48, 0x89, 0x02]); // mov [rdx], rax

    code.mov_rcx_imm64(lapic_base);
    code.push(&[0x31, 0xc0]); // xor eax, eax
    for i in 0u32..8 {
        code.push(&[0x0b, 0x81]); // or eax, dword ptr [rcx + disp32]
        code.push(&(0x200 + i * 0x10).to_le_bytes());
    }
    code.mov_rdx_imm64(LAPIC_IRR_AT_ARM_ADDR);
    code.push(&[0x48, 0x89, 0x02]); // mov [rdx], rax

    code.push(&[0x31, 0xc0]); // xor eax, eax
    for i in 0u32..8 {
        code.push(&[0x0b, 0x81]); // or eax, dword ptr [rcx + disp32]
        code.push(&(0x100 + i * 0x10).to_le_bytes());
    }
    code.mov_rdx_imm64(LAPIC_ISR_AT_ARM_ADDR);
    code.push(&[0x48, 0x89, 0x02]); // mov [rdx], rax

    code.mov_rdx_imm64(ARMED_ADDR);
    code.mov_m64_rdx_imm32(1);

    code.mov_rdx_imm64(IRQ_COUNT_ADDR);
    let idle_loop = code.pos();
    code.push(&[0xfa]); // cli
    code.cmp_m64_rdx_imm8(2);
    let jae_done = code.jae_placeholder();
    code.push(&[0xfb, 0xf4]); // sti; hlt
    code.jmp_back(idle_loop);
    let done_pos = code.pos();
    code.patch(jae_done, done_pos);
    let done_halt = code.pos();
    code.push(&[0xfb, 0xf4]); // sti; hlt
    code.jmp_back(done_halt);

    assert!(code.0.len() <= 0x1000, "code size {}", code.0.len());
    seg[CODE_OFF..CODE_OFF + code.0.len()].copy_from_slice(&code.0);

    let elf = build_elf64(
        CODE_ADDR,
        &[ElfPhdrSpec {
            p_offset: 0x200,
            p_paddr: SEG_BASE,
            p_filesz: seg.len() as u64,
            p_memsz: seg.len() as u64,
        }],
        &[(0x200, &seg)],
    );

    UnackedBlkIrqGuest {
        elf,
        disk: Arc::new(disk),
        irq_count_addr: IRQ_COUNT_ADDR,
        armed_addr: ARMED_ADDR,
        first_irq_status_addr: FIRST_IRQ_STATUS_ADDR,
        armed_irq_status_addr: ARMED_IRQ_STATUS_ADDR,
        lapic_irr_at_arm_addr: LAPIC_IRR_AT_ARM_ADDR,
        lapic_isr_at_arm_addr: LAPIC_ISR_AT_ARM_ADDR,
        second_irq_status_before_addr: SECOND_IRQ_STATUS_BEFORE_ADDR,
        second_irq_status_after_addr: SECOND_IRQ_STATUS_AFTER_ADDR,
        second_acked_addr: SECOND_ACKED_ADDR,
    }
}

#[test]
fn restore_raises_a_device_interrupt_the_saved_state_still_holds() {
    let Some(blk_irq_line) = query_blk_irq_line() else {
        return;
    };
    let blk_base = virtio_mmio_addr(1).expect("block mmio").raw();
    let guest = build_unacked_blk_irq_guest_elf(blk_base, blk_irq_line);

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
        root_disk: Some(make_block(&guest.disk, true, 16)),
        output_capacity: 4096,
        agent_channel: None,
        extra: Default::default(),
    };

    let mut machine = X86_64Machine::start(make_cfg(), &mut Cursor::new(guest.elf))
        .expect("start unacked-IRQ guest");

    let arm_deadline = Instant::now() + FAULT_DEADLINE;
    loop {
        let armed = read_guest_u64(&machine, guest.armed_addr);
        let irq_count = read_guest_u64(&machine, guest.irq_count_addr);
        assert!(
            irq_count <= 1,
            "unexpected extra interrupt before pause (irq_count={irq_count})"
        );
        if armed == 1 && irq_count == 1 {
            break;
        }
        assert!(
            Instant::now() < arm_deadline,
            "guest did not arm with unacked InterruptStatus (armed={armed}, irq_count={irq_count})"
        );
        thread::sleep(Duration::from_millis(1));
    }

    machine.pause().expect("pause armed guest");
    assert_eq!(read_guest_u64(&machine, guest.irq_count_addr), 1);
    assert_eq!(
        read_guest_u64(&machine, guest.first_irq_status_addr),
        u64::from(INTERRUPT_VRING)
    );
    assert_eq!(
        read_guest_u64(&machine, guest.armed_irq_status_addr),
        u64::from(INTERRUPT_VRING)
    );
    assert_eq!(read_guest_u64(&machine, guest.lapic_irr_at_arm_addr), 0);
    assert_eq!(read_guest_u64(&machine, guest.lapic_isr_at_arm_addr), 0);
    assert_eq!(read_guest_u64(&machine, guest.second_acked_addr), 0);

    let state = machine.save_state().expect("save_state");
    let mut ram = Vec::new();
    machine.save_ram(&mut ram).expect("save_ram");

    // Control: shows the guest is not being woken by anything else when resumed without restore.
    machine.resume();
    thread::sleep(Duration::from_millis(200));
    machine
        .pause()
        .expect("pause original machine after control");
    assert_eq!(
        read_guest_u64(&machine, guest.irq_count_addr),
        1,
        "control failed: original guest received another interrupt without restore"
    );
    assert_eq!(read_guest_u64(&machine, guest.second_acked_addr), 0);
    assert_eq!(machine.stop(), MachineExit::Stopped);
    drop(machine);

    let mut restored = X86_64Machine::restore(make_cfg(), &state, &mut Cursor::new(&ram))
        .expect("restore machine with unacked InterruptStatus")
        .start()
        .expect("start restored machine");

    let restore_deadline = Instant::now() + FAULT_DEADLINE;
    while read_guest_u64(&restored, guest.irq_count_addr) < 2
        || read_guest_u64(&restored, guest.second_acked_addr) == 0
    {
        assert!(
            Instant::now() < restore_deadline,
            "restored guest did not receive re-raised device interrupt \
             (irq_count={}, second_acked={}, status_before={}, status_after={})",
            read_guest_u64(&restored, guest.irq_count_addr),
            read_guest_u64(&restored, guest.second_acked_addr),
            read_guest_u64(&restored, guest.second_irq_status_before_addr),
            read_guest_u64(&restored, guest.second_irq_status_after_addr),
        );
        thread::sleep(Duration::from_millis(1));
    }

    restored.pause().expect("pause restored machine");
    assert_eq!(read_guest_u64(&restored, guest.irq_count_addr), 2);
    assert_eq!(read_guest_u64(&restored, guest.second_acked_addr), 1);
    assert_eq!(
        read_guest_u64(&restored, guest.second_irq_status_before_addr),
        u64::from(INTERRUPT_VRING)
    );
    assert_eq!(
        read_guest_u64(&restored, guest.second_irq_status_after_addr),
        0
    );
    assert_eq!(restored.stop(), MachineExit::Stopped);
}
