use crate::asm::{Asm64, COND_EQ, COND_NE, IMAGE_HEADER_SIZE, PSCI_CPU_ON_64, build_arm64_image};
use crate::helpers::{TINY_DEADLINE, kvm_available, make_block, make_pattern_disk, read_guest_u64};
use rvisor_vivid::arm64::layout::{
    GIC_DIST_ADDR, GIC_REDIST_ADDR, MIN_RAM_BYTES, RAM_BASE, UART_ADDR, virtio_mmio_addr,
    virtio_mmio_spi,
};
use rvisor_vivid::arm64::{Arm64Machine, ConsoleConfig, MachineConfig, MachineExit};
use rvisor_vivid::block::{VIRTIO_BLK_S_OK, VIRTIO_BLK_T_IN};
use rvisor_vivid::console;
use rvisor_vivid::mmio::{
    REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL, REG_INTERRUPT_ACK, REG_INTERRUPT_STATUS,
    REG_QUEUE_DESC_HIGH, REG_QUEUE_DESC_LOW, REG_QUEUE_DEVICE_HIGH, REG_QUEUE_DEVICE_LOW,
    REG_QUEUE_DRIVER_HIGH, REG_QUEUE_DRIVER_LOW, REG_QUEUE_NOTIFY, REG_QUEUE_NUM, REG_QUEUE_READY,
    REG_QUEUE_SEL, REG_STATUS, STATUS_ACKNOWLEDGE, STATUS_DRIVER, STATUS_DRIVER_OK,
    STATUS_FEATURES_OK,
};
use rvisor_vivid::queue::{VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE};
use std::io::Cursor;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

pub(crate) fn write_vq_desc(
    buf: &mut [u8],
    desc_idx: usize,
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
) {
    let off = desc_idx * 16;
    buf[off..off + 8].copy_from_slice(&addr.to_le_bytes());
    buf[off + 8..off + 12].copy_from_slice(&len.to_le_bytes());
    buf[off + 12..off + 14].copy_from_slice(&flags.to_le_bytes());
    buf[off + 14..off + 16].copy_from_slice(&next.to_le_bytes());
}

pub(crate) fn encode_blk_hdr(req_type: u32, sector: u64) -> [u8; 16] {
    let mut hdr = [0u8; 16];
    hdr[0..4].copy_from_slice(&req_type.to_le_bytes());
    hdr[8..16].copy_from_slice(&sector.to_le_bytes());
    hdr
}

pub(crate) fn emit_virtio_mmio_write(code: &mut Asm64, base_reg: u32, offset: u64, val: u32) {
    code.mov_u32(1, val);
    code.str_w(1, base_reg, offset as u32);
}

pub(crate) fn emit_virtio_queue_setup(
    code: &mut Asm64,
    base_reg: u32,
    queue_sel: u32,
    queue_size: u32,
    desc_addr: u64,
    avail_addr: u64,
    used_addr: u64,
) {
    emit_virtio_mmio_write(code, base_reg, REG_QUEUE_SEL, queue_sel);
    emit_virtio_mmio_write(code, base_reg, REG_QUEUE_NUM, queue_size);
    emit_virtio_mmio_write(code, base_reg, REG_QUEUE_DESC_LOW, desc_addr as u32);
    emit_virtio_mmio_write(
        code,
        base_reg,
        REG_QUEUE_DESC_HIGH,
        (desc_addr >> 32) as u32,
    );
    emit_virtio_mmio_write(code, base_reg, REG_QUEUE_DRIVER_LOW, avail_addr as u32);
    emit_virtio_mmio_write(
        code,
        base_reg,
        REG_QUEUE_DRIVER_HIGH,
        (avail_addr >> 32) as u32,
    );
    emit_virtio_mmio_write(code, base_reg, REG_QUEUE_DEVICE_LOW, used_addr as u32);
    emit_virtio_mmio_write(
        code,
        base_reg,
        REG_QUEUE_DEVICE_HIGH,
        (used_addr >> 32) as u32,
    );
    emit_virtio_mmio_write(code, base_reg, REG_QUEUE_READY, 1);
}

pub(crate) fn emit_hex_nibbles(
    code: &mut Asm64,
    val_reg: u32,
    dst_reg: u32,
    lut_reg: u32,
    mask_f_reg: u32,
    count: usize,
) {
    for i in (0..count).rev() {
        code.movz_x(3, (i * 4) as u16, 0);
        code.lsr_x_reg(2, val_reg, 3);
        code.and_x_reg(2, 2, mask_f_reg);
        code.ldrb_reg(2, lut_reg, 2);
        code.strb_post(2, dst_reg, 1);
    }
}

pub(crate) struct SnapshotRoundTripGuest {
    pub(crate) image: Vec<u8>,
    pub(crate) disk: Arc<Vec<u8>>,
    pub(crate) sector_sums: Vec<u64>,
    pub(crate) bsp_counter_addr: u64,
    pub(crate) ap_counter_addr: u64,
    pub(crate) blk_irq_count_addr: u64,
    pub(crate) con_irq_count_addr: u64,
    pub(crate) blk_reads_done_addr: u64,
    pub(crate) pending_irq_armed_addr: u64,
    pub(crate) error_addr: u64,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Phase1Mode {
    // ACK virtio-blk InterruptStatus while GICD_ISPENDR1 keeps the SPI pending, so only
    // the restored vGICv3 can deliver it after cut 0.
    GicPendingOnly,
    // Keep virtio-blk InterruptStatus non-zero and clear GICD_ICPENDR1, so only
    // restore_into_shared pulsing irqfd can deliver it after restore.
    DevicePendingOnly,
}

pub(crate) fn build_snapshot_round_trip_guest_image(
    num_sectors: usize,
    mode: Phase1Mode,
) -> SnapshotRoundTripGuest {
    assert!(num_sectors.is_power_of_two() && num_sectors <= 32);
    let sector_mask = (num_sectors - 1) as u64;
    let con_base = virtio_mmio_addr(0).expect("console mmio").raw();
    let blk_base = virtio_mmio_addr(1).expect("block mmio").raw();
    let con_spi = virtio_mmio_spi(0).expect("console spi");
    let blk_spi = virtio_mmio_spi(1).expect("block spi");
    assert!(con_spi < 4 && blk_spi < 4);
    let con_intid = 32 + con_spi;
    let blk_intid = 32 + blk_spi;

    const Q_SIZE: u32 = 16;
    const IMAGE_SIZE: u64 = 0x2_0000;
    const SEC_OFF: usize = 0x1000;
    const VBAR_OFF: usize = 0x2000;
    const IRQ_HANDLER_OFF: usize = 0x3000;
    const SYNC_HANDLER_OFF: usize = 0x3800;
    const STACK_TOP_OFF: usize = 0x5000;
    const DATA_OFF: usize = 0x5000;
    const BLK_DESC_OFF: usize = 0x6000;
    const BLK_AVAIL_OFF: usize = 0x7000;
    const BLK_USED_OFF: usize = 0x8000;
    const BLK_BUF_OFF: usize = 0x9000;
    const CON_RX_DESC_OFF: usize = 0xa000;
    const CON_RX_AVAIL_OFF: usize = 0xb000;
    const CON_RX_USED_OFF: usize = 0xc000;
    const CON_RX_BUF_OFF: usize = 0xd000;
    const CON_TX_DESC_OFF: usize = 0xe000;
    const CON_TX_AVAIL_OFF: usize = 0xf000;
    const CON_TX_USED_OFF: usize = 0x1_0000;
    const CON_TX_BUF_OFF: usize = 0x1_1000;

    let base = RAM_BASE.raw();
    let sec_entry = base + SEC_OFF as u64;
    let vbar_addr = base + VBAR_OFF as u64;
    let stack_top = base + STACK_TOP_OFF as u64;
    let bsp_counter_addr = base + DATA_OFF as u64;
    let ap_counter_addr = base + DATA_OFF as u64 + 0x08;
    let blk_irq_count_addr = base + DATA_OFF as u64 + 0x10;
    let con_irq_count_addr = base + DATA_OFF as u64 + 0x18;
    let blk_reads_done_addr = base + DATA_OFF as u64 + 0x20;
    let seq_addr = base + DATA_OFF as u64 + 0x28;
    let pending_irq_armed_addr = base + DATA_OFF as u64 + 0x30;
    let error_addr = base + DATA_OFF as u64 + 0x38;
    let hex_lut_addr = base + DATA_OFF as u64 + 0x40;
    let expected_sums_addr = base + DATA_OFF as u64 + 0x100;

    let blk_desc_addr = base + BLK_DESC_OFF as u64;
    let blk_avail_addr = base + BLK_AVAIL_OFF as u64;
    let blk_used_addr = base + BLK_USED_OFF as u64;
    let blk_hdr_addr = base + BLK_BUF_OFF as u64;
    let blk_status_addr = base + BLK_BUF_OFF as u64 + 0x100;
    let blk_data_addr = base + BLK_BUF_OFF as u64 + 0x200;

    let con_rx_desc_addr = base + CON_RX_DESC_OFF as u64;
    let con_rx_avail_addr = base + CON_RX_AVAIL_OFF as u64;
    let con_rx_used_addr = base + CON_RX_USED_OFF as u64;
    let con_rx_buf_addr = base + CON_RX_BUF_OFF as u64;
    let con_tx_desc_addr = base + CON_TX_DESC_OFF as u64;
    let con_tx_avail_addr = base + CON_TX_AVAIL_OFF as u64;
    let con_tx_used_addr = base + CON_TX_USED_OFF as u64;
    let con_tx_buf_addr = base + CON_TX_BUF_OFF as u64;

    let disk = make_pattern_disk(num_sectors);
    let mut sector_sums = Vec::with_capacity(num_sectors);
    let mut data_page = vec![0u8; 0x300];
    data_page[0x40..0x50].copy_from_slice(b"0123456789abcdef");
    for s in 0..num_sectors {
        let mut sum = 0u64;
        for w in 0..64usize {
            let off = s * 512 + w * 8;
            sum = sum.wrapping_add(u64::from_le_bytes(
                disk[off..off + 8].try_into().expect("u64"),
            ));
        }
        sector_sums.push(sum);
        data_page[0x100 + s * 8..0x100 + (s + 1) * 8].copy_from_slice(&sum.to_le_bytes());
    }

    // Pre-populated virtqueue descriptors and initial probe request.
    let mut blk_desc = vec![0u8; 16 * 16];
    write_vq_desc(&mut blk_desc, 0, blk_hdr_addr, 16, VIRTQ_DESC_F_NEXT, 1);
    write_vq_desc(
        &mut blk_desc,
        1,
        blk_data_addr,
        512,
        VIRTQ_DESC_F_WRITE | VIRTQ_DESC_F_NEXT,
        2,
    );
    write_vq_desc(&mut blk_desc, 2, blk_status_addr, 1, VIRTQ_DESC_F_WRITE, 0);

    let mut blk_avail = vec![0u8; 64];
    blk_avail[2..4].copy_from_slice(&1u16.to_le_bytes());
    blk_avail[4..6].copy_from_slice(&0u16.to_le_bytes());

    let mut blk_buf = vec![0u8; 0x400];
    blk_buf[0..16].copy_from_slice(&encode_blk_hdr(VIRTIO_BLK_T_IN, 0));
    blk_buf[0x100] = 0xff;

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

    let mut con_tx_desc = vec![0u8; 16 * 16];
    write_vq_desc(&mut con_tx_desc, 0, con_tx_buf_addr, 16, 0, 0);

    // Secondary vCPU (vCPU 1): spin incrementing AP_COUNTER_ADDR.
    let mut sec = Asm64::new();
    sec.mov_u64(4, ap_counter_addr);
    sec.movz_x(5, 0, 0);
    let sec_loop = sec.pos();
    sec.add_x_imm(5, 5, 1);
    sec.stlr_x(5, 4);
    sec.b_back(sec_loop);

    // Vector stubs at VBAR_OFF + 0x200 (EL1h sync) and VBAR_OFF + 0x280 (EL1h IRQ).
    let mut sync_stub = Asm64::new();
    sync_stub.emit(Asm64::b_rel(
        ((SYNC_HANDLER_OFF - (VBAR_OFF + 0x200)) / 4) as i32,
    ));
    let mut irq_stub = Asm64::new();
    irq_stub.emit(Asm64::b_rel(
        ((IRQ_HANDLER_OFF - (VBAR_OFF + 0x280)) / 4) as i32,
    ));

    // Sync exception handler: record 0xDEAD_0001 and power off loudly.
    let mut sync_handler = Asm64::new();
    sync_handler.mov_u64(1, error_addr);
    sync_handler.mov_u32(2, 0xdead_0001);
    sync_handler.stlr_x(2, 1);
    sync_handler.emit_psci_system_off();

    // IRQ handler: save x0..x3, read ICC_IAR1_EL1, ACK virtio InterruptStatus, bump counter, EOI.
    let mut irq = Asm64::new();
    irq.stp_sp_push(0, 1);
    irq.stp_sp_push(2, 3);
    irq.mrs_icc_iar1_el1(0);

    irq.cmp_w_imm(0, blk_intid);
    let not_blk = irq.b_cond_placeholder(COND_NE);
    irq.mov_u64(1, blk_base);
    irq.ldr_w(2, 1, REG_INTERRUPT_STATUS as u32);
    irq.str_w(2, 1, REG_INTERRUPT_ACK as u32);
    irq.mov_u64(1, blk_irq_count_addr);
    irq.ldr_x(2, 1, 0);
    irq.add_x_imm(2, 2, 1);
    irq.stlr_x(2, 1);
    let blk_to_eoi = irq.b_placeholder();

    let check_con = irq.pos();
    irq.patch_b_cond(not_blk, COND_NE, check_con);
    irq.cmp_w_imm(0, con_intid);
    let not_con = irq.b_cond_placeholder(COND_NE);
    irq.mov_u64(1, con_base);
    irq.ldr_w(2, 1, REG_INTERRUPT_STATUS as u32);
    irq.str_w(2, 1, REG_INTERRUPT_ACK as u32);
    irq.mov_u64(1, con_irq_count_addr);
    irq.ldr_x(2, 1, 0);
    irq.add_x_imm(2, 2, 1);
    irq.stlr_x(2, 1);

    let eoi_lbl = irq.pos();
    irq.patch_b(blk_to_eoi, eoi_lbl);
    irq.msr_icc_eoir1_el1(0);
    irq.isb();

    let done_irq = irq.pos();
    irq.patch_b_cond(not_con, COND_NE, done_irq);
    irq.ldp_sp_pop(2, 3);
    irq.ldp_sp_pop(0, 1);
    irq.eret();

    // BSP main code.
    let mut code = Asm64::new();
    code.msr_daifset(2); // keep IRQs masked during Phase 1
    code.mov_u64(1, stack_top);
    code.add_x_imm(31, 1, 0); // mov sp, x1
    code.mov_u64(1, vbar_addr);
    code.msr_vbar_el1(1);
    code.isb();

    // Wake redistributor 0 (GICR_WAKER at GIC_REDIST_ADDR + 0x14).
    code.mov_u64(2, GIC_REDIST_ADDR.raw());
    code.movz_w(3, 2, 0);
    code.ldr_w(4, 2, 0x14);
    code.bic_w_reg(4, 4, 3);
    code.str_w(4, 2, 0x14);
    let wait_waker = code.pos();
    code.ldr_w(4, 2, 0x14);
    code.tbnz_w_back(4, 2, wait_waker);

    // Configure GICv3 distributor for con_intid and blk_intid (Group 1, prio 0, edge, routed to BSP).
    let spi_mask = (1u32 << con_spi) | (1u32 << blk_spi);
    let icfgr_val = (2u32 << (2 * con_spi)) | (2u32 << (2 * blk_spi));
    code.mov_u64(1, GIC_DIST_ADDR.raw());
    code.mov_u32(4, spi_mask);
    code.str_w(4, 1, 0x084); // GICD_IGROUPR1
    code.movz_w(4, 0, 0);
    code.str_w(4, 1, 0x420); // GICD_IPRIORITYR for INTIDs 32..35
    code.mov_u32(4, icfgr_val);
    code.str_w(4, 1, 0xc08); // GICD_ICFGR2 (edge-triggered)

    code.mrs_mpidr_el1(5);
    code.mov_u64(6, 0x0000_00ff_00ff_ffff);
    code.and_x_reg(5, 5, 6);
    code.mov_u64(7, GIC_DIST_ADDR.raw() + 0x6000 + 8 * u64::from(con_intid));
    code.str_x(5, 7, 0);
    code.mov_u64(7, GIC_DIST_ADDR.raw() + 0x6000 + 8 * u64::from(blk_intid));
    code.str_x(5, 7, 0);

    code.mov_u32(4, spi_mask);
    code.str_w(4, 1, 0x104); // GICD_ISENABLER1
    code.mov_u32(4, 0x12); // ARE_NS | EnableGrp1A
    code.str_w(4, 1, 0x000); // GICD_CTLR
    code.dsb_sy();

    // GICv3 CPU system register interface.
    code.movz_x(4, 1, 0);
    code.msr_icc_sre_el1(4);
    code.isb();
    code.movz_x(4, 0xff, 0);
    code.msr_icc_pmr_el1(4);
    code.isb();
    code.movz_x(4, 1, 0);
    code.msr_icc_igrpen1_el1(4);
    code.isb();

    // Program non-default 8250 registers so serial state is exercised in snapshots.
    code.mov_u64(1, UART_ADDR.raw());
    for (reg_off, val) in [
        (3u32, 0x83u16),
        (0, 0x05),
        (1, 0x01),
        (3, 0x03),
        (2, 0x01),
        (4, 0x03),
        (7, 0x5a),
    ] {
        code.movz_w(2, val, 0);
        code.strb(2, 1, reg_off);
    }

    // Start secondary vCPU (vCPU 1, MPIDR 1) via PSCI CPU_ON.
    code.movz_x(1, 1, 0);
    code.mov_u64(2, sec_entry);
    code.movz_x(3, 0, 0);
    code.mov_u32(0, PSCI_CPU_ON_64);
    code.hvc0();

    // Save invariant pointers in callee-saved registers.
    code.mov_u64(22, hex_lut_addr);
    code.mov_u64(23, blk_base);
    code.mov_u64(24, con_base);
    code.mov_u64(25, bsp_counter_addr);
    code.mov_u64(26, sector_mask);
    code.movz_x(28, 0xf, 0);

    // Bring up virtio-blk (queue 0).
    emit_virtio_mmio_write(&mut code, 23, REG_STATUS, 0);
    emit_virtio_mmio_write(&mut code, 23, REG_STATUS, STATUS_ACKNOWLEDGE);
    emit_virtio_mmio_write(
        &mut code,
        23,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER,
    );
    emit_virtio_mmio_write(&mut code, 23, REG_DRIVER_FEATURES_SEL, 0);
    emit_virtio_mmio_write(&mut code, 23, REG_DRIVER_FEATURES, 0);
    emit_virtio_mmio_write(&mut code, 23, REG_DRIVER_FEATURES_SEL, 1);
    emit_virtio_mmio_write(&mut code, 23, REG_DRIVER_FEATURES, 1);
    emit_virtio_mmio_write(
        &mut code,
        23,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
    );
    emit_virtio_queue_setup(
        &mut code,
        23,
        0,
        Q_SIZE,
        blk_desc_addr,
        blk_avail_addr,
        blk_used_addr,
    );
    emit_virtio_mmio_write(
        &mut code,
        23,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
    );

    // Bring up virtio-console (queue 0 RX + queue 1 TX).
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
    emit_virtio_queue_setup(
        &mut code,
        24,
        1,
        Q_SIZE,
        con_tx_desc_addr,
        con_tx_avail_addr,
        con_tx_used_addr,
    );
    emit_virtio_mmio_write(
        &mut code,
        24,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
    );
    emit_virtio_mmio_write(&mut code, 24, REG_QUEUE_NOTIFY, 0);

    // Phase 1 (IRQs masked): complete 1 probe block read, wait until GICD_ISPENDR1 latches
    // blk_intid, ACK virtio-blk InterruptStatus so only GICv3 holds the pending IRQ, arm host
    // flag, wait for console RX byte after cut 0 restore, then unmask IRQs.
    code.dsb_sy();
    emit_virtio_mmio_write(&mut code, 23, REG_QUEUE_NOTIFY, 0);
    let wait_probe_blk = code.pos();
    code.ldr_x(1, 25, 0);
    code.add_x_imm(1, 1, 1);
    code.stlr_x(1, 25);
    code.mov_u64(1, blk_used_addr + 2);
    code.ldarh(2, 1);
    code.cmp_w_imm(2, 1);
    code.b_cond_back(COND_NE, wait_probe_blk);

    code.mov_u64(1, GIC_DIST_ADDR.raw());
    code.mov_u32(3, 1u32 << blk_spi);
    let wait_ispendr = code.pos();
    code.ldr_w(2, 1, 0x204); // GICD_ISPENDR1
    code.tst_w_reg(2, 3);
    code.b_cond_back(COND_EQ, wait_ispendr);

    let mut bad_dev_status: Option<usize> = None;
    let mut gic_not_cleared: Option<usize> = None;
    match mode {
        Phase1Mode::GicPendingOnly => {
            // Clear virtio-blk InterruptStatus while blk_intid stays pending in GICD_ISPENDR1.
            code.ldr_w(2, 23, REG_INTERRUPT_STATUS as u32);
            code.str_w(2, 23, REG_INTERRUPT_ACK as u32);
        }
        Phase1Mode::DevicePendingOnly => {
            // Keep virtio-blk InterruptStatus non-zero, clear blk_intid in GICD_ICPENDR1,
            // and verify through GICD_ISPENDR1 that the distributor no longer holds it.
            code.ldr_w(2, 23, REG_INTERRUPT_STATUS as u32);
            code.cmp_w_imm(2, 0);
            bad_dev_status = Some(code.b_cond_placeholder(COND_EQ));
            code.str_w(3, 1, 0x284); // GICD_ICPENDR1
            code.dsb_sy();
            code.ldr_w(2, 1, 0x204); // GICD_ISPENDR1
            code.tst_w_reg(2, 3);
            gic_not_cleared = Some(code.b_cond_placeholder(COND_NE));
        }
    }

    code.mov_u64(1, pending_irq_armed_addr);
    code.movz_x(2, 1, 0);
    code.stlr_x(2, 1);

    let wait_go = code.pos();
    code.ldr_x(1, 25, 0);
    code.add_x_imm(1, 1, 1);
    code.stlr_x(1, 25);
    code.mov_u64(1, con_rx_used_addr + 2);
    code.ldarh(2, 1);
    code.cmp_w_imm(2, 1);
    code.b_cond_back(COND_NE, wait_go);

    // Unmask IRQs and wait for the pending block SPI to deliver before Phase 2 issues any new
    // block request; a dropped pending SPI stalls here until the host deadline.
    code.msr_daifclr(2);
    code.isb();
    code.mov_u64(1, blk_irq_count_addr);
    let wait_pending_blk_irq = code.pos();
    code.ldr_x(2, 1, 0);
    code.cbz_x_back(2, wait_pending_blk_irq);

    // Phase 2: continuous loop with IRQs enabled reading sectors, checking sums, and writing
    // self-describing 16-byte console records `XXXXXXXX:SSCCCC\n`.
    code.movz_x(19, 0, 0); // seq = 0
    code.movz_x(20, 1, 0); // blk_avail_idx = 1
    code.movz_x(21, 0, 0); // con_tx_avail_idx = 0

    let main_loop = code.pos();
    code.ldr_x(1, 25, 0);
    code.add_x_imm(1, 1, 1);
    code.stlr_x(1, 25);

    // Prepare virtio-blk header for sector = seq & sector_mask.
    code.mov_u64(4, blk_hdr_addr);
    code.mov_u32(5, VIRTIO_BLK_T_IN);
    code.str_w(5, 4, 0);
    code.movz_w(5, 0, 0);
    code.str_w(5, 4, 4);
    code.and_x_reg(5, 19, 26);
    code.str_x(5, 4, 8);
    code.mov_u64(4, blk_status_addr);
    code.movz_w(5, 0xff, 0);
    code.strb(5, 4, 0);

    // Submit block descriptor 0 at slot (x20 & 15), increment x20, notify queue 0.
    code.and_x_reg(4, 20, 28);
    code.add_x_reg(4, 4, 4);
    code.mov_u64(5, blk_avail_addr + 4);
    code.movz_w(6, 0, 0);
    code.strh_reg(6, 5, 4);
    code.add_x_imm(20, 20, 1);
    code.mov_u64(5, blk_avail_addr + 2);
    code.stlrh(20, 5);
    code.dsb_sy();
    code.str_w(6, 23, REG_QUEUE_NOTIFY as u32);

    // Wait for BLK_USED.idx == (x20 & 0xffff).
    let wait_blk = code.pos();
    code.ldr_x(1, 25, 0);
    code.add_x_imm(1, 1, 1);
    code.stlr_x(1, 25);
    code.mov_u64(4, blk_used_addr + 2);
    code.ldarh(5, 4);
    code.movz_x(6, 0xffff, 0);
    code.and_x_reg(6, 20, 6);
    code.cmp_w_reg(5, 6);
    code.b_cond_back(COND_NE, wait_blk);

    // Verify BLK_STATUS == VIRTIO_BLK_S_OK.
    code.mov_u64(4, blk_status_addr);
    code.ldrb(5, 4, 0);
    code.cmp_w_imm(5, u32::from(VIRTIO_BLK_S_OK));
    let bad_status = code.b_cond_placeholder(COND_NE);

    // Compute wrapping sum of 64 u64 words in BLK_DATA_ADDR and check against expected table.
    code.movz_x(27, 0, 0);
    code.mov_u64(4, blk_data_addr);
    code.movz_x(5, 64, 0);
    let sum_loop = code.pos();
    code.ldr_x(6, 4, 0);
    code.add_x_reg(27, 27, 6);
    code.add_x_imm(4, 4, 8);
    code.sub_x_imm(5, 5, 1);
    code.cbnz_x_back(5, sum_loop);

    code.and_x_reg(4, 19, 26);
    code.movz_x(5, 3, 0);
    code.lsl_x_reg(4, 4, 5);
    code.mov_u64(5, expected_sums_addr);
    code.ldr_x_reg(6, 5, 4);
    code.cmp_x_reg(27, 6);
    let bad_sum = code.b_cond_placeholder(COND_NE);

    // Increment BLK_READS_DONE_ADDR.
    code.mov_u64(4, blk_reads_done_addr);
    code.ldr_x(5, 4, 0);
    code.add_x_imm(5, 5, 1);
    code.stlr_x(5, 4);

    // Format `XXXXXXXX:SSCCCC\n` (16 bytes) into CON_TX_BUF_ADDR.
    code.mov_u64(4, con_tx_buf_addr);
    emit_hex_nibbles(&mut code, 19, 4, 22, 28, 8);
    code.movz_w(5, u16::from(b':'), 0);
    code.strb_post(5, 4, 1);
    code.and_x_reg(6, 19, 26);
    emit_hex_nibbles(&mut code, 6, 4, 22, 28, 2);
    emit_hex_nibbles(&mut code, 27, 4, 22, 28, 4);
    code.movz_w(5, u16::from(b'\n'), 0);
    code.strb_post(5, 4, 1);

    // Submit console TX descriptor 0 at slot (x21 & 15), increment x21, notify queue 1.
    code.and_x_reg(4, 21, 28);
    code.add_x_reg(4, 4, 4);
    code.mov_u64(5, con_tx_avail_addr + 4);
    code.movz_w(6, 0, 0);
    code.strh_reg(6, 5, 4);
    code.add_x_imm(21, 21, 1);
    code.mov_u64(5, con_tx_avail_addr + 2);
    code.stlrh(21, 5);
    code.dsb_sy();
    code.movz_w(6, 1, 0);
    code.str_w(6, 24, REG_QUEUE_NOTIFY as u32);

    // Wait for CON_TX_USED.idx == (x21 & 0xffff).
    let wait_con = code.pos();
    code.ldr_x(1, 25, 0);
    code.add_x_imm(1, 1, 1);
    code.stlr_x(1, 25);
    code.mov_u64(4, con_tx_used_addr + 2);
    code.ldarh(5, 4);
    code.movz_x(6, 0xffff, 0);
    code.and_x_reg(6, 21, 6);
    code.cmp_w_reg(5, 6);
    code.b_cond_back(COND_NE, wait_con);

    // seq += 1; SEQ_ADDR = seq; repeat forever.
    code.add_x_imm(19, 19, 1);
    code.mov_u64(4, seq_addr);
    code.stlr_x(19, 4);
    code.b_back(main_loop);

    // Failure exits.
    let status_fail = code.pos();
    code.patch_b_cond(bad_status, COND_NE, status_fail);
    code.mov_u64(4, error_addr);
    code.mov_u32(5, 0xdead_0002);
    code.stlr_x(5, 4);
    code.emit_psci_system_off();

    let sum_fail = code.pos();
    code.patch_b_cond(bad_sum, COND_NE, sum_fail);
    code.mov_u64(4, error_addr);
    code.mov_u32(5, 0xdead_0003);
    code.stlr_x(5, 4);
    code.emit_psci_system_off();

    if let Some(idx) = bad_dev_status {
        let lbl = code.pos();
        code.patch_b_cond(idx, COND_EQ, lbl);
        code.mov_u64(4, error_addr);
        code.mov_u32(5, 0xdead_0004);
        code.stlr_x(5, 4);
        code.emit_psci_system_off();
    }
    if let Some(idx) = gic_not_cleared {
        let lbl = code.pos();
        code.patch_b_cond(idx, COND_NE, lbl);
        code.mov_u64(4, error_addr);
        code.mov_u32(5, 0xdead_0005);
        code.stlr_x(5, 4);
        code.emit_psci_system_off();
    }

    assert!(
        IMAGE_HEADER_SIZE + code.words().len() * 4 <= SEC_OFF,
        "main code exceeded SEC_OFF: {} bytes",
        code.words().len() * 4
    );
    let sec_bytes = sec.bytes();
    let sync_stub_bytes = sync_stub.bytes();
    let irq_stub_bytes = irq_stub.bytes();
    let irq_bytes = irq.bytes();
    let sync_bytes = sync_handler.bytes();
    assert!(sec_bytes.len() <= 0x1000);
    assert!(irq_bytes.len() <= 0x800);
    assert!(sync_bytes.len() <= 0x800);

    let image = build_arm64_image(
        0,
        IMAGE_SIZE,
        0,
        code.words(),
        &[
            (SEC_OFF, &sec_bytes),
            (VBAR_OFF + 0x200, &sync_stub_bytes),
            (VBAR_OFF + 0x280, &irq_stub_bytes),
            (IRQ_HANDLER_OFF, &irq_bytes),
            (SYNC_HANDLER_OFF, &sync_bytes),
            (DATA_OFF, &data_page),
            (BLK_DESC_OFF, &blk_desc),
            (BLK_AVAIL_OFF, &blk_avail),
            (BLK_BUF_OFF, &blk_buf),
            (CON_RX_DESC_OFF, &con_rx_desc),
            (CON_RX_AVAIL_OFF, &con_rx_avail),
            (CON_TX_DESC_OFF, &con_tx_desc),
        ],
    );

    SnapshotRoundTripGuest {
        image,
        disk: Arc::new(disk),
        sector_sums,
        bsp_counter_addr,
        ap_counter_addr,
        blk_irq_count_addr,
        con_irq_count_addr,
        blk_reads_done_addr,
        pending_irq_armed_addr,
        error_addr,
    }
}

// ---------------------------------------------------------------------------
// Test 11: Snapshot and restore round-trip across cuts (2-vCPU tiny guest)
// ---------------------------------------------------------------------------

#[test]
fn snapshot_and_restore_round_trip_across_cuts() {
    if !kvm_available() {
        return;
    }

    const NUM_SECTORS: usize = 32;
    const CUTS: usize = 20;
    const RECORD_LEN: usize = 16;

    let t0 = Instant::now();
    let guest = build_snapshot_round_trip_guest_image(NUM_SECTORS, Phase1Mode::GicPendingOnly);
    let make_cfg = || MachineConfig {
        ram_bytes: MIN_RAM_BYTES,
        vcpus: 2,
        initrd: None,
        extra_cmdline: String::new(),
        console: ConsoleConfig {
            output_capacity: 256 * 1024,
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

    // Cut 0: deterministic pending SPI in GICD_ISPENDR1 while IRQs are masked and virtio-blk
    // InterruptStatus is already cleared, so only the restored GICv3 can deliver it.
    let (state0, bsp_at_cut0, ap_at_cut0) = {
        let deadline = Instant::now() + TINY_DEADLINE;
        let mut m = Arm64Machine::start(make_cfg(), &mut Cursor::new(&guest.image))
            .expect("start initial 2-vCPU arm64 guest");

        while read_guest_u64(&m, guest.pending_irq_armed_addr) == 0
            || read_guest_u64(&m, guest.ap_counter_addr) == 0
            || read_guest_u64(&m, guest.bsp_counter_addr) == 0
        {
            assert_eq!(
                read_guest_u64(&m, guest.error_addr),
                0,
                "guest reported error {:#x}",
                read_guest_u64(&m, guest.error_addr)
            );
            assert!(
                Instant::now() < deadline,
                "guest did not arm pending IRQ (armed={}, bsp={}, ap={}, err={:#x})",
                read_guest_u64(&m, guest.pending_irq_armed_addr),
                read_guest_u64(&m, guest.bsp_counter_addr),
                read_guest_u64(&m, guest.ap_counter_addr),
                read_guest_u64(&m, guest.error_addr),
            );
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

    let mut machine = Arm64Machine::restore(make_cfg(), &state0, &mut Cursor::new(&ram_buf))
        .expect("restore from pending-IRQ cut")
        .start()
        .expect("start restored machine after cut 0");

    let deadline = Instant::now() + TINY_DEADLINE;
    assert!(
        read_guest_u64(&machine, guest.bsp_counter_addr) >= bsp_at_cut0,
        "BSP counter regressed after cut 0"
    );
    assert!(
        read_guest_u64(&machine, guest.ap_counter_addr) >= ap_at_cut0,
        "AP counter regressed after cut 0"
    );
    assert_eq!(machine.write_console_input(b"G"), 1);
    while read_guest_u64(&machine, guest.blk_irq_count_addr) == 0
        || read_guest_u64(&machine, guest.con_irq_count_addr) == 0
        || read_guest_u64(&machine, guest.blk_reads_done_addr) < 2
        || machine.console_output().total_written() < (2 * RECORD_LEN) as u64
        || read_guest_u64(&machine, guest.bsp_counter_addr) <= bsp_at_cut0
        || read_guest_u64(&machine, guest.ap_counter_addr) <= ap_at_cut0
    {
        assert_eq!(
            read_guest_u64(&machine, guest.error_addr),
            0,
            "guest reported error {:#x} after cut 0",
            read_guest_u64(&machine, guest.error_addr)
        );
        assert!(
            Instant::now() < deadline,
            "restored guest did not deliver the restored pending block SPI (stalled before \
             Phase 2 if blk_irq == 0) or advance both vCPUs \
             (blk_irq={}, con_irq={}, blk_reads={}, console_bytes={}, bsp={}, ap={}, err={:#x})",
            read_guest_u64(&machine, guest.blk_irq_count_addr),
            read_guest_u64(&machine, guest.con_irq_count_addr),
            read_guest_u64(&machine, guest.blk_reads_done_addr),
            machine.console_output().total_written(),
            read_guest_u64(&machine, guest.bsp_counter_addr),
            read_guest_u64(&machine, guest.ap_counter_addr),
            read_guest_u64(&machine, guest.error_addr),
        );
        thread::sleep(Duration::from_millis(1));
    }

    // 20 live cuts at varied delays while IRQs are enabled, both vCPUs are counting, block reads
    // are looping, and console TX is streaming.
    let delays_ms: [u64; CUTS] = [0, 1, 2, 0, 3, 1, 4, 0, 2, 5, 1, 0, 3, 2, 1, 0, 4, 2, 1, 3];
    let min_records_before_cut: [u64; CUTS] =
        [1, 2, 1, 3, 1, 4, 2, 1, 5, 2, 1, 3, 2, 4, 1, 2, 3, 1, 2, 3];

    let mut last_bsp = bsp_at_cut0;
    let mut last_ap = ap_at_cut0;
    let mut last_blk_reads = 0u64;

    for cut in 0..CUTS {
        let cut_deadline = Instant::now() + TINY_DEADLINE;
        let target_bytes = min_records_before_cut[cut] * RECORD_LEN as u64;
        while machine.console_output().total_written() < target_bytes
            || read_guest_u64(&machine, guest.bsp_counter_addr) <= last_bsp
            || read_guest_u64(&machine, guest.ap_counter_addr) <= last_ap
            || read_guest_u64(&machine, guest.blk_reads_done_addr) <= last_blk_reads
        {
            assert_eq!(
                read_guest_u64(&machine, guest.error_addr),
                0,
                "guest reported error {:#x} before cut {cut}",
                read_guest_u64(&machine, guest.error_addr)
            );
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

        machine = Arm64Machine::restore(make_cfg(), &state, &mut Cursor::new(&ram_buf))
            .expect("restore at cut")
            .start()
            .expect("start restored machine at cut");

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

    let final_deadline = Instant::now() + TINY_DEADLINE;
    while machine.console_output().total_written() < (3 * RECORD_LEN) as u64
        || read_guest_u64(&machine, guest.bsp_counter_addr) <= last_bsp
        || read_guest_u64(&machine, guest.ap_counter_addr) <= last_ap
        || read_guest_u64(&machine, guest.blk_reads_done_addr) <= last_blk_reads
    {
        assert_eq!(
            read_guest_u64(&machine, guest.error_addr),
            0,
            "guest reported error {:#x} after final cut",
            read_guest_u64(&machine, guest.error_addr)
        );
        assert!(
            Instant::now() < final_deadline,
            "guest stalled after final cut \
             (bsp={}, ap={}, blk_reads={}, console_bytes={}, err={:#x})",
            read_guest_u64(&machine, guest.bsp_counter_addr),
            read_guest_u64(&machine, guest.ap_counter_addr),
            read_guest_u64(&machine, guest.blk_reads_done_addr),
            machine.console_output().total_written(),
            read_guest_u64(&machine, guest.error_addr),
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
    assert_eq!(read_guest_u64(&machine, guest.error_addr), 0);
    assert_eq!(machine.stop(), MachineExit::Stopped);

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
    eprintln!(
        "arm64 tiny snapshot/restore across 1 pending-IRQ + {CUTS} live cuts ({record_count} records) completed in {:?}",
        t0.elapsed()
    );
}
