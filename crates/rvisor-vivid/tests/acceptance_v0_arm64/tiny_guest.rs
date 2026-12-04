use crate::asm::{Asm64, COND_EQ, COND_HS, COND_NE, PSCI_CPU_ON_64, build_arm64_image};
use crate::helpers::{
    NISV_FAULT_ADDR, TINY_DEADLINE, UNCLAIMED_MMIO_ADDR, kvm_available, read_guest_u64, tiny_config,
};
use rvisor_vivid::Error;
use rvisor_vivid::arm64::layout::{MIN_RAM_BYTES, RAM_ALIGN, RAM_BASE, UART_ADDR};
use rvisor_vivid::arm64::{Arm64Machine, MachineExit};
use std::io::Cursor;
use std::thread;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Test 1: 8250 over MMIO and power-off
// ---------------------------------------------------------------------------

#[test]
fn uart_8250_over_mmio_and_power_off() {
    if !kvm_available() {
        return;
    }

    let mut code = Asm64::new();
    code.mov_u64(1, UART_ADDR.raw()); // x1 = UART_ADDR

    // Polled 8250 initialization sequence:
    // 1. Set DLAB (LCR = 0x83), write divisor latch DLL = 0x01, DLM = 0x00 (must not emit TX).
    code.movz_w(2, 0x83, 0); // movz w2, #0x83 (LCR: DLAB | 8N1)
    code.strb(2, 1, 3); // strb w2, [x1, #3] (LCR)
    code.movz_w(2, 0x01, 0); // movz w2, #0x01 (DLL)
    code.strb(2, 1, 0); // strb w2, [x1, #0] (DLL)
    code.movz_w(2, 0x00, 0); // movz w2, #0x00 (DLM)
    code.strb(2, 1, 1); // strb w2, [x1, #1] (DLM)

    // 2. Clear DLAB (LCR = 0x03), disable interrupts (IER = 0), enable FIFO (FCR = 1),
    //    set DTR|RTS (MCR = 3).
    code.movz_w(2, 0x03, 0); // movz w2, #0x03 (LCR: 8N1)
    code.strb(2, 1, 3); // strb w2, [x1, #3] (LCR)
    code.movz_w(2, 0x00, 0); // movz w2, #0x00 (IER)
    code.strb(2, 1, 1); // strb w2, [x1, #1] (IER)
    code.movz_w(2, 0x01, 0); // movz w2, #0x01 (FCR: enable FIFO)
    code.strb(2, 1, 2); // strb w2, [x1, #2] (FCR)
    code.movz_w(2, 0x03, 0); // movz w2, #0x03 (MCR: DTR|RTS)
    code.strb(2, 1, 4); // strb w2, [x1, #4] (MCR)

    // 3. Verify IIR reports 16550A FIFO enabled ((IIR & 0xc0) == 0xc0).
    code.ldrb(2, 1, 2); // ldrb w2, [x1, #2] (IIR)
    code.movz_w(3, 0xc0, 0); // movz w3, #0xc0
    code.and_x_reg(2, 2, 3); // and x2, x2, x3
    code.cmp_w_imm(2, 0xc0); // cmp w2, #0xc0
    let bad_iir = code.b_cond_placeholder(COND_NE);

    // 4. Verify scratch register (SCR at offset 7) round-trips, and offset 8 reads as 0xff.
    code.movz_w(2, 0x5a, 0); // movz w2, #0x5a
    code.strb(2, 1, 7); // strb w2, [x1, #7] (SCR)
    code.ldrb(3, 1, 7); // ldrb w3, [x1, #7] (SCR)
    code.cmp_w_imm(3, 0x5a); // cmp w3, #0x5a
    let bad_scr = code.b_cond_placeholder(COND_NE);

    code.ldrb(3, 1, 8); // ldrb w3, [x1, #8] (non-register offset inside UART window)
    code.cmp_w_imm(3, 0xff); // cmp w3, #0xff
    let bad_gap = code.b_cond_placeholder(COND_NE);

    // 5. Transmit marker using polled LSR check, then PSCI SYSTEM_OFF.
    code.emit_uart_polled_str(1, 2, 3, 4, b"VIVID-ARM64-UART-OK\n");
    code.emit_psci_system_off();

    let fail_label = code.pos();
    code.patch_b_cond(bad_iir, COND_NE, fail_label);
    code.patch_b_cond(bad_scr, COND_NE, fail_label);
    code.patch_b_cond(bad_gap, COND_NE, fail_label);
    code.emit_uart_str(1, 2, b"UART-ERR\n");
    code.emit_psci_system_off();

    let img = build_arm64_image(0, 0x1_0000, 0, code.words(), &[]);
    let t0 = Instant::now();
    let mut machine = Arm64Machine::start(tiny_config(1), &mut Cursor::new(img))
        .expect("Arm64Machine::start (uart)");
    let exit = machine.wait_exit(t0 + TINY_DEADLINE);
    eprintln!("arm64 tiny uart+poweroff completed in {:?}", t0.elapsed());

    assert_eq!(exit, Some(MachineExit::PowerOff));
    assert_eq!(
        machine.serial_output().snapshot(),
        b"VIVID-ARM64-UART-OK\n",
        "serial output mismatch: {:?}",
        String::from_utf8_lossy(&machine.serial_output().snapshot())
    );
}

// ---------------------------------------------------------------------------
// Test 2: Reset (distinct from PowerOff)
// ---------------------------------------------------------------------------

#[test]
fn psci_reset_is_distinct_from_power_off() {
    if !kvm_available() {
        return;
    }

    let mut code = Asm64::new();
    code.emit_psci_system_reset();
    let img = build_arm64_image(0, 0x1_0000, 0, code.words(), &[]);

    let t0 = Instant::now();
    let mut machine = Arm64Machine::start(tiny_config(1), &mut Cursor::new(img))
        .expect("Arm64Machine::start (reset)");
    let exit = machine.wait_exit(t0 + TINY_DEADLINE);
    eprintln!("arm64 tiny reset completed in {:?}", t0.elapsed());

    assert_eq!(exit, Some(MachineExit::Reset));
    assert_ne!(exit, Some(MachineExit::PowerOff));
}

// ---------------------------------------------------------------------------
// Test 3: Unclaimed MMIO returns all ones and NISV injects external data abort
// ---------------------------------------------------------------------------

#[test]
fn unclaimed_mmio_and_nisv_external_data_abort() {
    if !kvm_available() {
        return;
    }

    const VBAR_OFF: usize = 0x2000; // 2 KiB aligned
    const HANDLER_OFF: usize = 0x3000;

    // Main guest code (loaded at RAM_BASE + 0x40):
    let mut main = Asm64::new();
    main.mov_u64(10, UART_ADDR.raw()); // x10 = UART_ADDR
    main.mov_u64(11, RAM_BASE.raw() + VBAR_OFF as u64); // x11 = VBAR_EL1
    main.msr_vbar_el1(11); // msr vbar_el1, x11
    main.isb(); // isb

    // 1. Read 64 bits from unclaimed MMIO (outside every device); expect all ones.
    main.mov_u64(5, UNCLAIMED_MMIO_ADDR); // x5 = UNCLAIMED_MMIO_ADDR
    main.ldr_x(4, 5, 0); // ldr x4, [x5]
    main.cmn_x_imm(4, 1); // cmn x4, #1 (sets Z iff x4 == u64::MAX)
    let mmio_bad = main.b_cond_placeholder(COND_NE);
    // Also check unclaimed MMIO write is ignored and execution continues.
    main.str_x(4, 5, 0); // str x4, [x5]
    main.emit_uart_str(10, 6, b"MMIO=ONES\n");
    let after_mmio = main.b_placeholder();

    let mmio_bad_lbl = main.pos();
    main.patch_b_cond(mmio_bad, COND_NE, mmio_bad_lbl);
    main.emit_uart_str(10, 6, b"MMIO=BAD\n");

    let after_mmio_lbl = main.pos();
    main.patch_b(after_mmio, after_mmio_lbl);

    // 2. Execute a post-index load with writeback from an unmapped address (`ESR_EL2.ISV == 0`).
    // KVM reports `VmExit::Nisv`, `Arm64::handle_exit` injects an external data abort, and
    // execution vectors to `VBAR_EL1 + 0x200`.
    main.mov_u64(3, NISV_FAULT_ADDR); // x3 = NISV_FAULT_ADDR
    main.ldr_x_post(1, 3, 8); // ldr x1, [x3], #8
    // Should not be reached: the abort redirects control to the vector handler.
    main.emit_uart_str(10, 6, b"DABT=MISSED\n");
    main.emit_psci_system_off();

    // EL1h synchronous vector stub at VBAR_OFF + 0x200: branch to HANDLER_OFF.
    let mut vec_stub = Asm64::new();
    let vec_branch_words = ((HANDLER_OFF - (VBAR_OFF + 0x200)) / 4) as i32;
    vec_stub.emit(Asm64::b_rel(vec_branch_words)); // b handler

    // Synchronous abort handler at HANDLER_OFF: verify EC=0x25 (data abort from current EL),
    // DFSC=0x10 (synchronous external abort), and FAR_EL1 == NISV_FAULT_ADDR.
    let mut handler = Asm64::new();
    handler.mov_u64(10, UART_ADDR.raw()); // x10 = UART_ADDR
    handler.mrs_esr_el1(1); // mrs x1, esr_el1
    handler.mrs_far_el1(2); // mrs x2, far_el1

    // Check EC == 0x25: (esr_el1 >> 26) & 0x3f == 0x25
    handler.movz_x(3, 26, 0); // mov x3, #26
    handler.lsr_x_reg(4, 1, 3); // lsr x4, x1, x3
    handler.movz_x(5, 0x3f, 0); // mov x5, #0x3f
    handler.and_x_reg(4, 4, 5); // and x4, x4, #0x3f
    handler.cmp_w_imm(4, 0x25); // cmp w4, #0x25
    let bad_ec = handler.b_cond_placeholder(COND_NE);

    // Check DFSC == 0x10: esr_el1 & 0x3f == 0x10
    handler.and_x_reg(4, 1, 5); // and x4, x1, #0x3f
    handler.cmp_w_imm(4, 0x10); // cmp w4, #0x10
    let bad_dfsc = handler.b_cond_placeholder(COND_NE);

    // Check FAR_EL1 == NISV_FAULT_ADDR
    handler.mov_u64(6, NISV_FAULT_ADDR); // x6 = NISV_FAULT_ADDR
    handler.cmp_x_reg(2, 6); // cmp x2, x6
    let bad_far = handler.b_cond_placeholder(COND_NE);

    handler.emit_uart_str(10, 6, b"DABT=OK\n");
    handler.emit_psci_system_off();

    let dabt_fail = handler.pos();
    handler.patch_b_cond(bad_ec, COND_NE, dabt_fail);
    handler.patch_b_cond(bad_dfsc, COND_NE, dabt_fail);
    handler.patch_b_cond(bad_far, COND_NE, dabt_fail);
    handler.emit_uart_str(10, 6, b"DABT=BAD\n");
    handler.emit_psci_system_off();

    let vec_bytes = vec_stub.bytes();
    let handler_bytes = handler.bytes();
    let img = build_arm64_image(
        0,
        0x1_0000,
        0,
        main.words(),
        &[
            (VBAR_OFF + 0x200, &vec_bytes),
            (HANDLER_OFF, &handler_bytes),
        ],
    );

    let t0 = Instant::now();
    let mut machine = Arm64Machine::start(tiny_config(1), &mut Cursor::new(img))
        .expect("Arm64Machine::start (unclaimed+nisv)");
    let exit = machine.wait_exit(t0 + TINY_DEADLINE);
    eprintln!("arm64 tiny unclaimed+nisv completed in {:?}", t0.elapsed());

    assert_eq!(exit, Some(MachineExit::PowerOff));
    assert_eq!(
        machine.serial_output().snapshot(),
        b"MMIO=ONES\nDABT=OK\n",
        "serial output mismatch: {:?}",
        String::from_utf8_lossy(&machine.serial_output().snapshot())
    );
}

// ---------------------------------------------------------------------------
// Test 4: Every configured vCPU comes online (1, 2, 3 vCPUs, tiny guest)
// ---------------------------------------------------------------------------

#[test]
fn every_configured_vcpu_comes_online_tiny_guest() {
    if !kvm_available() {
        return;
    }

    const IMAGE_SIZE: u64 = 0x1_0000; // 64 KiB -> write_boot_data places DTB at RAM_BASE + 2 MiB
    const EXPECTED_DTB_ADDR: u64 = RAM_BASE.raw() + RAM_ALIGN;
    const SECONDARY_OFF: usize = 0x1000;
    const SECONDARY_ENTRY_ADDR: u64 = RAM_BASE.raw() + SECONDARY_OFF as u64;
    const OBSERVED_X0_ADDR: u64 = RAM_BASE.raw() + 0x8000;
    const DONE_FLAGS_ADDR: u64 = RAM_BASE.raw() + 0x8100;

    // Boot CPU:
    // 1. Saves x0 to OBSERVED_X0_ADDR and verifies x0 == EXPECTED_DTB_ADDR and FDT magic.
    // 2. Prints "DTB=OK\nC0\n" to the UART.
    // 3. Walks the DTB structure block, extracts every `/cpus/cpu@*/reg` 64-bit MPIDR,
    //    and for each MPIDR != boot_mpidr calls PSCI CPU_ON(mpidr, SECONDARY_ENTRY_ADDR, idx),
    //    waits for `[DONE_FLAGS_ADDR + idx] != 0`, then powers off.
    let mut boot = Asm64::new();
    boot.mov_x(19, 0); // x19 = x0 (DTB address)
    boot.mov_u64(20, UART_ADDR.raw()); // x20 = UART_ADDR

    boot.mov_u64(1, OBSERVED_X0_ADDR); // x1 = OBSERVED_X0_ADDR
    boot.str_x(19, 1, 0); // str x19, [x1]

    boot.mov_u64(1, EXPECTED_DTB_ADDR); // x1 = EXPECTED_DTB_ADDR
    boot.cmp_x_reg(19, 1); // cmp x19, x1
    let bad_dtb_addr = boot.b_cond_placeholder(COND_NE);

    // Check FDT header magic (big-endian 0xd00dfeed at [x19 + 0]).
    boot.ldr_w(1, 19, 0); // ldr w1, [x19, #0]
    boot.rev_w(1, 1); // rev w1, w1
    boot.mov_u32(2, 0xd00d_feed); // mov w2, #0xd00dfeed
    boot.cmp_w_reg(1, 2); // cmp w1, w2
    let bad_dtb_magic = boot.b_cond_placeholder(COND_NE);

    boot.emit_uart_str(20, 1, b"DTB=OK\nC0\n");

    // Read boot CPU affinity (MPIDR_EL1 & 0x0000_00ff_00ff_ffff) into x21.
    boot.mrs_mpidr_el1(21); // mrs x21, mpidr_el1
    boot.mov_u64(22, 0x0000_00ff_00ff_ffff); // x22 = MPIDR_AFFINITY_MASK
    boot.and_x_reg(21, 21, 22); // and x21, x21, x22

    // FDT structure and strings block pointers.
    boot.ldr_w(1, 19, 8); // ldr w1, [x19, #8] (off_dt_struct BE)
    boot.rev_w(1, 1); // rev w1, w1
    boot.add_x_reg(10, 19, 1); // x10 = dt_struct cursor
    boot.ldr_w(2, 19, 36); // ldr w2, [x19, #36] (size_dt_struct BE)
    boot.rev_w(2, 2); // rev w2, w2
    boot.add_x_reg(11, 10, 2); // x11 = dt_struct end
    boot.ldr_w(3, 19, 12); // ldr w3, [x19, #12] (off_dt_strings BE)
    boot.rev_w(3, 3); // rev w3, w3
    boot.add_x_reg(24, 19, 3); // x24 = dt_strings base

    boot.movz_x(23, 1, 0); // x23 = next secondary index (1, 2, ...)
    boot.movz_x(25, 0, 0); // x25 = in_cpu_node flag
    boot.movz_x(26, 3, 0); // x26 = 3 (4-byte alignment mask)
    boot.mov_u32(27, u32::from_le_bytes(*b"cpu@")); // w27 = "cpu@" LE
    boot.movz_x(28, 32, 0); // x28 = 32 (shift count for combining u64)

    let fdt_loop = boot.pos();
    boot.cmp_x_reg(10, 11); // cmp x10, x11
    let loop_done = boot.b_cond_placeholder(COND_HS);

    boot.ldr_w(12, 10, 0); // ldr w12, [x10] (token BE)
    boot.rev_w(12, 12); // rev w12, w12
    boot.add_x_imm(10, 10, 4); // x10 += 4

    // FDT_BEGIN_NODE (1)?
    boot.cmp_w_imm(12, 1);
    let not_begin = boot.b_cond_placeholder(COND_NE);
    boot.movz_x(25, 0, 0); // in_cpu = 0
    boot.ldr_w(13, 10, 0); // ldr w13, [x10] (first 4 bytes of node name; 4-byte aligned)
    boot.cmp_w_reg(13, 27); // cmp w13, "cpu@"
    let not_cpu_name = boot.b_cond_placeholder(COND_NE);
    boot.movz_x(25, 1, 0); // in_cpu = 1
    let after_cpu_check = boot.pos();
    boot.patch_b_cond(not_cpu_name, COND_NE, after_cpu_check);
    // Advance x10 past NUL-terminated node name, aligned up to 4 bytes.
    let name_scan = boot.pos();
    boot.ldrb_post(14, 10, 1); // ldrb w14, [x10], #1
    boot.cbnz_w_back(14, name_scan); // cbnz w14, name_scan
    boot.add_x_imm(10, 10, 3); // add x10, x10, #3
    boot.bic_x_reg(10, 10, 26); // bic x10, x10, #3
    boot.b_back(fdt_loop);

    // FDT_END_NODE (2)?
    let chk_end_node = boot.pos();
    boot.patch_b_cond(not_begin, COND_NE, chk_end_node);
    boot.cmp_w_imm(12, 2);
    let not_end_node = boot.b_cond_placeholder(COND_NE);
    boot.movz_x(25, 0, 0); // in_cpu = 0
    boot.b_back(fdt_loop);

    // FDT_PROP (3)?
    let chk_prop = boot.pos();
    boot.patch_b_cond(not_end_node, COND_NE, chk_prop);
    boot.cmp_w_imm(12, 3);
    let not_prop = boot.b_cond_placeholder(COND_NE);
    boot.ldr_w(13, 10, 0); // w13 = val_len BE
    boot.rev_w(13, 13);
    boot.ldr_w(14, 10, 4); // w14 = nameoff BE
    boot.rev_w(14, 14);
    boot.add_x_imm(10, 10, 8); // x10 -> property value

    // If in_cpu != 0 && val_len == 8 && prop_name == "reg\0", start that secondary CPU.
    let skip_not_cpu = boot.cbz_x_placeholder(25);
    boot.cmp_w_imm(13, 8);
    let skip_not_len8 = boot.b_cond_placeholder(COND_NE);
    boot.add_x_reg(15, 24, 14); // x15 = dt_strings + nameoff
    boot.ldrb(16, 15, 0);
    boot.cmp_w_imm(16, u32::from(b'r'));
    let skip_r = boot.b_cond_placeholder(COND_NE);
    boot.ldrb(16, 15, 1);
    boot.cmp_w_imm(16, u32::from(b'e'));
    let skip_e = boot.b_cond_placeholder(COND_NE);
    boot.ldrb(16, 15, 2);
    boot.cmp_w_imm(16, u32::from(b'g'));
    let skip_g = boot.b_cond_placeholder(COND_NE);
    boot.ldrb(16, 15, 3);
    boot.cmp_w_imm(16, 0);
    let skip_nul = boot.b_cond_placeholder(COND_NE);

    // Read big-endian 64-bit MPIDR as two 4-byte-aligned 32-bit loads (MMU is off).
    boot.ldr_w(15, 10, 0); // w15 = mpidr_hi BE
    boot.rev_w(15, 15);
    boot.ldr_w(16, 10, 4); // w16 = mpidr_lo BE
    boot.rev_w(16, 16);
    boot.lsl_x_reg(15, 15, 28); // x15 = mpidr_hi << 32
    boot.orr_x_reg(1, 15, 16); // x1 = target_mpidr

    // Skip the boot CPU itself.
    boot.cmp_x_reg(1, 21);
    let skip_boot_cpu = boot.b_cond_placeholder(COND_EQ);

    // Call PSCI CPU_ON(x1 = target_mpidr, x2 = SECONDARY_ENTRY_ADDR, x3 = x23).
    boot.mov_u64(2, SECONDARY_ENTRY_ADDR);
    boot.mov_x(3, 23);
    boot.mov_u32(0, PSCI_CPU_ON_64);
    boot.hvc0();
    let cpu_on_err = boot.cbnz_x_placeholder(0);

    // Wait for secondary CPU `x23` to report and set `[DONE_FLAGS_ADDR + x23] = 1`.
    boot.mov_u64(15, DONE_FLAGS_ADDR);
    boot.add_x_reg(15, 15, 23);
    let wait_sec = boot.pos();
    boot.ldarb(16, 15);
    boot.cbz_w_back(16, wait_sec);
    boot.add_x_imm(23, 23, 1);

    let prop_advance = boot.pos();
    boot.patch_cbz_x(skip_not_cpu, 25, prop_advance);
    boot.patch_b_cond(skip_not_len8, COND_NE, prop_advance);
    boot.patch_b_cond(skip_r, COND_NE, prop_advance);
    boot.patch_b_cond(skip_e, COND_NE, prop_advance);
    boot.patch_b_cond(skip_g, COND_NE, prop_advance);
    boot.patch_b_cond(skip_nul, COND_NE, prop_advance);
    boot.patch_b_cond(skip_boot_cpu, COND_EQ, prop_advance);
    boot.add_x_imm(15, 13, 3); // x15 = (val_len + 3) & ~3
    boot.bic_x_reg(15, 15, 26);
    boot.add_x_reg(10, 10, 15);
    boot.b_back(fdt_loop);

    // FDT_NOP (4) continues; FDT_END (9) or anything else finishes.
    let chk_nop = boot.pos();
    boot.patch_b_cond(not_prop, COND_NE, chk_nop);
    boot.cmp_w_imm(12, 4);
    boot.b_cond_back(COND_EQ, fdt_loop);

    let done_lbl = boot.pos();
    boot.patch_b_cond(loop_done, COND_HS, done_lbl);
    boot.emit_psci_system_off();

    let dtb_err_lbl = boot.pos();
    boot.patch_b_cond(bad_dtb_addr, COND_NE, dtb_err_lbl);
    boot.patch_b_cond(bad_dtb_magic, COND_NE, dtb_err_lbl);
    boot.emit_uart_str(20, 1, b"DTB=BAD\n");
    boot.emit_psci_system_off();

    let cpu_on_err_lbl = boot.pos();
    boot.patch_cbnz_x(cpu_on_err, 0, cpu_on_err_lbl);
    boot.emit_uart_str(20, 1, b"CPU_ON=ERR\n");
    boot.emit_psci_system_off();

    // Secondary CPU entry at SECONDARY_OFF: x0 holds context_id (1, 2, ...).
    // Emits "C<n>\n" to UART, sets `[DONE_FLAGS_ADDR + x0] = 1`, then calls PSCI CPU_OFF.
    let mut sec = Asm64::new();
    sec.mov_u64(1, UART_ADDR.raw()); // x1 = UART_ADDR
    sec.movz_w(2, u16::from(b'C'), 0);
    sec.strb(2, 1, 0);
    sec.add_w_imm(2, 0, u32::from(b'0')); // w2 = '0' + context_id
    sec.strb(2, 1, 0);
    sec.movz_w(2, u16::from(b'\n'), 0);
    sec.strb(2, 1, 0);
    sec.mov_u64(3, DONE_FLAGS_ADDR);
    sec.add_x_reg(3, 3, 0);
    sec.movz_w(4, 1, 0);
    sec.stlrb(4, 3); // stlrb w4, [x3]
    sec.emit_psci_cpu_off();

    let sec_bytes = sec.bytes();
    let img = build_arm64_image(
        0,
        IMAGE_SIZE,
        0,
        boot.words(),
        &[(SECONDARY_OFF, &sec_bytes)],
    );

    for (vcpus, expected) in [
        (1u8, b"DTB=OK\nC0\n".as_slice()),
        (2u8, b"DTB=OK\nC0\nC1\n".as_slice()),
        (3u8, b"DTB=OK\nC0\nC1\nC2\n".as_slice()),
    ] {
        let t0 = Instant::now();
        let mut machine = Arm64Machine::start(tiny_config(vcpus), &mut Cursor::new(&img))
            .unwrap_or_else(|e| panic!("Arm64Machine::start ({vcpus} vCPUs): {e}"));
        let exit = machine.wait_exit(t0 + TINY_DEADLINE);
        eprintln!(
            "arm64 tiny {vcpus}-vCPU CPU_ON completed in {:?}",
            t0.elapsed()
        );

        assert_eq!(
            exit,
            Some(MachineExit::PowerOff),
            "vcpus={vcpus} serial={:?}",
            String::from_utf8_lossy(&machine.serial_output().snapshot())
        );
        assert_eq!(
            read_guest_u64(&machine, OBSERVED_X0_ADDR),
            EXPECTED_DTB_ADDR,
            "boot CPU x0 must match write_boot_data DTB placement"
        );
        assert_eq!(
            machine.serial_output().snapshot(),
            expected,
            "vcpus={vcpus} serial output mismatch: {:?}",
            String::from_utf8_lossy(&machine.serial_output().snapshot())
        );
    }
}

// ---------------------------------------------------------------------------
// Test 6: A malformed kernel image ends with an error; a faulting guest stops
// ---------------------------------------------------------------------------

#[test]
fn malformed_kernel_image_ends_with_an_error_and_a_faulting_guest_stops() {
    if !kvm_available() {
        return;
    }

    // 1. arm64 has no triple-fault exit: a guest faulting with `VBAR_EL1 = 0` loops inside KVM
    //    and never produces a fatal `VmExit`, so this checks only that `stop()` ends such a
    //    guest. The fatal-exit mapping is unit-tested in `arm64::machine`.
    {
        let mut code = Asm64::new();
        code.mov_u64(19, UART_ADDR.raw());
        code.emit_uart_str(19, 20, b"FAULT\n");
        code.emit(0x0000_0000); // udf #0 -> synchronous exception to unmapped VBAR_EL1=0

        let img = build_arm64_image(0, 0x1000, 0, code.words(), &[]);
        let t0 = Instant::now();
        let mut machine = Arm64Machine::start(tiny_config(1), &mut Cursor::new(img))
            .expect("Arm64Machine::start (fault loop)");
        assert!(
            machine.wait_serial(b"FAULT\n", t0 + TINY_DEADLINE),
            "guest did not reach fault instruction before deadline"
        );
        // Let the vCPU spin briefly in the unmapped-VBAR exception loop, then stop cleanly.
        thread::sleep(Duration::from_millis(50));
        let stop_start = Instant::now();
        let exit = machine.stop();
        assert_eq!(exit, MachineExit::Stopped);
        assert!(
            stop_start.elapsed() < TINY_DEADLINE,
            "stop() took {:?} on faulting guest",
            stop_start.elapsed()
        );
        eprintln!(
            "arm64 tiny unmapped-VBAR fault loop stopped cleanly in {:?}",
            t0.elapsed()
        );
    }

    // 2. Truncated image (shorter than 64-byte header).
    {
        let err = Arm64Machine::start(tiny_config(1), &mut Cursor::new(vec![0u8; 32]))
            .err()
            .expect("truncated image must fail before any vCPU runs");
        assert_eq!(err, Error::ImageTruncated);
    }

    // 3. Bad magic.
    {
        let mut img = build_arm64_image(0, 0x1000, 0, &[Asm64::b_rel(0)], &[]);
        img[56] ^= 0xff;
        let err = Arm64Machine::start(tiny_config(1), &mut Cursor::new(img))
            .err()
            .expect("bad magic must fail before any vCPU runs");
        assert_eq!(err, Error::ImageBadMagic);
    }

    // 4. Big-endian image (`flags` bit 0 set).
    {
        let img = build_arm64_image(0, 0x1000, 1, &[Asm64::b_rel(0)], &[]);
        let err = Arm64Machine::start(tiny_config(1), &mut Cursor::new(img))
            .err()
            .expect("big-endian image must fail before any vCPU runs");
        assert_eq!(err, Error::ImageBigEndian);
    }

    // 5. Zero `image_size`.
    {
        let img = build_arm64_image(0, 0, 0, &[Asm64::b_rel(0)], &[]);
        let err = Arm64Machine::start(tiny_config(1), &mut Cursor::new(img))
            .err()
            .expect("zero image_size must fail before any vCPU runs");
        assert_eq!(err, Error::ImageZeroSize);
    }

    // 6. File length exceeds `image_size`.
    {
        let img = build_arm64_image(0, 64, 0, &[Asm64::b_rel(0); 8], &[]);
        let err = Arm64Machine::start(tiny_config(1), &mut Cursor::new(img))
            .err()
            .expect("file_len > image_size must fail before any vCPU runs");
        assert!(matches!(err, Error::ImageFileExceedsImageSize { .. }));
    }

    // 7. `text_offset >= 2 MiB`.
    {
        let img = build_arm64_image(RAM_ALIGN, 0x1000, 0, &[Asm64::b_rel(0)], &[]);
        let err = Arm64Machine::start(tiny_config(1), &mut Cursor::new(img))
            .err()
            .expect("text_offset >= 2 MiB must fail before any vCPU runs");
        assert_eq!(
            err,
            Error::ImageTextOffsetTooLarge {
                text_offset: RAM_ALIGN,
                limit: RAM_ALIGN,
            }
        );
    }

    // 8. Image extends past configured guest RAM.
    {
        let img = build_arm64_image(0, MIN_RAM_BYTES + 0x1000, 0, &[Asm64::b_rel(0)], &[]);
        let err = Arm64Machine::start(tiny_config(1), &mut Cursor::new(img))
            .err()
            .expect("image outside guest RAM must fail before any vCPU runs");
        assert_eq!(
            err,
            Error::KernelOutsideRam {
                kernel_start: RAM_BASE.raw(),
                kernel_end: RAM_BASE.raw() + MIN_RAM_BYTES + 0x1000,
            }
        );
    }
}
