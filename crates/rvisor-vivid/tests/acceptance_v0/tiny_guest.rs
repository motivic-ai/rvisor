use std::fs::{File, OpenOptions};
use std::io::{Cursor, Read as _, Seek as _, SeekFrom, Write as _};
use std::time::Instant;

use rvisor_kernel_platform::{SystemEvent, VmExit};
use rvisor_vivid::Error;
use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend, VIRTIO_BLK_T_IN};
use rvisor_vivid::console;
use rvisor_vivid::mmio::{
    INTERRUPT_VRING, REG_INTERRUPT_ACK, REG_INTERRUPT_STATUS, REG_QUEUE_NOTIFY,
};
use rvisor_vivid::queue::{VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE};
use rvisor_vivid::x86_64::layout::{IOAPIC_ADDR, LAPIC_ADDR, virtio_mmio_addr};
use rvisor_vivid::x86_64::{ConsoleConfig, FatalExit, MachineConfig, MachineExit, X86_64Machine};

use crate::helpers::{encode_blk_hdr, temp_dir};
use crate::x86_helpers::*;

#[test]
fn queue_notifications_and_interrupts_bypass_the_vcpu_thread() {
    let Some(blk_irq_line) = query_blk_irq_line() else {
        return;
    };

    let blk_base = virtio_mmio_addr(1)
        .expect("virtio-mmio address for block slot 1")
        .raw();
    let ioapic_base = u64::from(IOAPIC_ADDR);
    let lapic_base = u64::from(LAPIC_ADDR);

    // Create a small backing disk in a fresh temporary directory.
    let tmp = temp_dir("notify-bypass");
    let disk_path = tmp.path().join("disk.img");
    let payload = b"VIVID-IOEVENTFD-BLOCK-PAYLOAD-01";
    let mut disk_contents = vec![0u8; 4096];
    disk_contents[..payload.len()].copy_from_slice(payload);
    {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&disk_path)
            .expect("create temp disk");
        f.write_all(&disk_contents).expect("write temp disk");
        f.sync_all().expect("sync temp disk");
    }
    let disk_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&disk_path)
        .expect("open temp disk");

    // Guest image layout: one 48 KiB segment loaded at 0x20_0000.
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
    const IRQ_FLAG_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x10;
    const IRQ_STATUS_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x18;
    const VQ_DESC_ADDR: u64 = SEG_BASE + VQ_DESC_OFF as u64;
    const VQ_AVAIL_ADDR: u64 = SEG_BASE + VQ_AVAIL_OFF as u64;
    const VQ_USED_ADDR: u64 = SEG_BASE + VQ_USED_OFF as u64;
    const BLK_REQ_ADDR: u64 = SEG_BASE + BLK_BUF_OFF as u64;
    const BLK_STATUS_ADDR: u64 = SEG_BASE + BLK_BUF_OFF as u64 + 0x100;
    const BLK_DATA_ADDR: u64 = SEG_BASE + BLK_BUF_OFF as u64 + 0x200;

    const IRQ_VECTOR: u8 = 0x40;

    let mut seg = vec![0u8; SEG_LEN];

    // 1. Page tables: identity-map 0..1 GiB (RAM) and 3..4 GiB (virtio-mmio, IOAPIC, LAPIC).
    init_identity_page_tables(&mut seg, PML4_OFF, PDPT_OFF, PD0_OFF, PD3_OFF, SEG_BASE);

    // 2. 64-bit IDT entry for `IRQ_VECTOR` using Vivid's 64-bit code selector (0x10).
    install_idt_gate(&mut seg, IDT_OFF, DATA_OFF, IDT_ADDR, IRQ_VECTOR, ISR_ADDR);

    // 3. Virtqueue 0 descriptor table + pre-published available ring entry for a sector-0 read.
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

    // avail.flags = 0, avail.idx = 1, avail.ring[0] = 0.
    seg[VQ_AVAIL_OFF + 2..VQ_AVAIL_OFF + 4].copy_from_slice(&1u16.to_le_bytes());
    seg[VQ_AVAIL_OFF + 4..VQ_AVAIL_OFF + 6].copy_from_slice(&0u16.to_le_bytes());

    // Request header (VIRTIO_BLK_T_IN at sector 0) and non-zero initial status byte.
    seg[BLK_BUF_OFF..BLK_BUF_OFF + 16].copy_from_slice(&encode_blk_hdr(VIRTIO_BLK_T_IN, 0));
    seg[BLK_BUF_OFF + 0x100] = 0xff;

    // 4. Interrupt handler at `ISR_ADDR`: reads InterruptStatus, writes InterruptACK, sends
    // LAPIC EOI, reports 'I' (or '!' if INTERRUPT_VRING was not set) on 8250, sets IRQ_FLAG.
    let mut isr = Asm64::new();
    isr.push(&[0x50, 0x51, 0x52]); // push rax; push rcx; push rdx
    isr.mov_rcx_imm64(blk_base);
    isr.mov_eax_m32_rcx_disp(REG_INTERRUPT_STATUS as u32);
    isr.mov_rdx_imm64(IRQ_STATUS_ADDR);
    isr.mov_m32_rdx_eax();
    isr.mov_m32_rcx_disp_eax(REG_INTERRUPT_ACK as u32);
    // Save InterruptStatus bit check before clobbering eax.
    isr.test_al_imm8(INTERRUPT_VRING as u8);
    let jz_bad_irq = isr.je_placeholder();
    isr.emit_serial_byte(b'I');
    let jmp_after_report = isr.jmp_placeholder();
    let bad_irq_pos = isr.pos();
    isr.patch(jz_bad_irq, bad_irq_pos);
    isr.emit_serial_byte(b'!');
    let after_report_pos = isr.pos();
    isr.patch(jmp_after_report, after_report_pos);
    isr.emit_serial_byte(b'\n');
    // LAPIC EOI.
    isr.mov_rax_imm64(lapic_base);
    isr.mov_m32_rax_disp_imm32(0xb0, 0);
    // Mark interrupt handled.
    isr.mov_rdx_imm64(IRQ_FLAG_ADDR);
    isr.mov_m64_rdx_imm32(1);
    isr.push(&[0x5a, 0x59, 0x58, 0x48, 0xcf]); // pop rdx; pop rcx; pop rax; iretq
    assert!(isr.0.len() <= 0x1000);
    seg[ISR_OFF..ISR_OFF + isr.0.len()].copy_from_slice(&isr.0);

    // 5. Main guest code at `CODE_ADDR`.
    let mut code = Asm64::new();
    code.emit_apic_and_ioapic_setup(
        PML4_ADDR,
        IDTR_ADDR,
        lapic_base,
        ioapic_base,
        blk_irq_line,
        IRQ_VECTOR,
    );
    code.emit_virtio_blk_bringup(blk_base, 8, VQ_DESC_ADDR, VQ_AVAIL_ADDR, VQ_USED_ADDR);

    // 4-byte write to `REG_QUEUE_NOTIFY` — intercepted by `ioeventfd` with no vCPU exit.
    code.mov_m32_rax_disp_imm32(REG_QUEUE_NOTIFY as u32, 0);

    // Wait for the interrupt handler to run (race-free `cli; cmp; jne; sti; hlt; jmp`).
    code.mov_rdx_imm64(IRQ_FLAG_ADDR);
    let wait_loop = code.pos();
    code.push(&[0xfa]); // cli
    code.cmp_m64_rdx_imm8(0);
    let jne_after_irq = code.jne_placeholder();
    code.push(&[0xfb, 0xf4]); // sti; hlt
    code.jmp_back(wait_loop);
    let after_irq = code.pos();
    code.patch(jne_after_irq, after_irq);
    code.push(&[0xfa]); // cli

    // Verify used.idx == 1 and block status == VIRTIO_BLK_S_OK (0).
    code.mov_rax_imm64(VQ_USED_ADDR + 2);
    code.cmp_m16_rax_imm8(1);
    let jne_bad_used = code.jne_placeholder();

    code.mov_rax_imm64(BLK_STATUS_ADDR);
    code.cmp_m8_rax_imm8(0);
    let jne_bad_status = code.jne_placeholder();

    // Emit "D:" + payload bytes read from disk + "\n" on 8250.
    code.emit_serial_byte(b'D');
    code.emit_serial_byte(b':');
    code.mov_rsi_imm64(BLK_DATA_ADDR);
    code.mov_rcx_imm64(payload.len() as u64);
    code.mov_dx_imm16(0x3f8);
    let tx_loop = code.pos();
    code.mov_al_m8_rsi();
    code.out_dx_al();
    code.inc_rsi();
    code.dec_rcx();
    code.jne_back(tx_loop);
    code.emit_serial_byte(b'\n');
    let jmp_reset = code.jmp_placeholder();

    let bad_used_pos = code.pos();
    code.patch(jne_bad_used, bad_used_pos);
    code.emit_serial_byte(b'U');
    code.emit_serial_byte(b'\n');
    let jmp_reset2 = code.jmp_placeholder();

    let bad_status_pos = code.pos();
    code.patch(jne_bad_status, bad_status_pos);
    code.emit_serial_byte(b'S');
    code.emit_serial_byte(b'\n');

    // Reset via keyboard controller port 0x64 = 0xfe.
    let reset_pos = code.pos();
    code.patch(jmp_reset, reset_pos);
    code.patch(jmp_reset2, reset_pos);
    code.emit_kbd_reset();
    assert!(code.0.len() <= 0x1000);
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

    let backend = FileBlockBackend::new(disk_file).expect("FileBlockBackend::new");
    let block =
        Block::new(Box::new(backend) as Box<dyn BlockBackend>, true, 64).expect("Block::new");

    let deadline = Instant::now() + FAULT_DEADLINE;
    let mut machine = X86_64Machine::start(
        MachineConfig {
            ram_bytes: MIN_RAM_BYTES,
            vcpus: 1,
            initrd: None,
            extra_cmdline: String::new(),
            console: ConsoleConfig {
                output_capacity: 4096,
                input_capacity: 4096,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: Some(block),
            output_capacity: 0,
            agent_channel: None,
            extra: Default::default(),
        },
        &mut Cursor::new(elf),
    )
    .expect("start notify-bypass guest");

    // Read the expected payload directly from the backing disk file to compare against what
    // the guest reported reading.
    let mut expected_from_disk = vec![0u8; payload.len()];
    {
        let mut verify_file = File::open(&disk_path).expect("reopen temp disk");
        verify_file
            .seek(SeekFrom::Start(0))
            .expect("seek temp disk");
        verify_file
            .read_exact(&mut expected_from_disk)
            .expect("read temp disk");
    }
    let mut expected_data_report = Vec::with_capacity(2 + expected_from_disk.len() + 1);
    expected_data_report.extend_from_slice(b"D:");
    expected_data_report.extend_from_slice(&expected_from_disk);
    expected_data_report.push(b'\n');

    let saw_irq = machine.wait_serial(b"I\n", deadline);
    let saw_data = machine.wait_serial(&expected_data_report, deadline);
    let exit = machine.wait_exit(deadline);
    let counters = machine.exit_counters();
    let serial_snap = machine.serial_output().snapshot();

    assert!(
        saw_irq,
        "guest did not report virtio-blk interrupt on 8250 (exit={exit:?}, serial={:?})",
        String::from_utf8_lossy(&serial_snap)
    );
    assert!(
        saw_data,
        "guest did not report disk payload on 8250 (exit={exit:?}, serial={:?})",
        String::from_utf8_lossy(&serial_snap)
    );
    assert_eq!(
        exit,
        Some(MachineExit::Reset),
        "guest must end with MachineExit::Reset (serial={:?})",
        String::from_utf8_lossy(&serial_snap)
    );
    assert_eq!(
        counters.queue_notify_exits, 0,
        "QueueNotify write must bypass vCPU thread via ioeventfd (counters={counters:?})"
    );
    assert!(
        counters.mmio_exits > 0,
        "virtio-mmio setup and InterruptACK must still produce MMIO exits (counters={counters:?})"
    );
}

pub(crate) const INITRD_MARKER: &str = "VIVID-INITRD-INIT";

#[test]
fn guest_reset_and_power_off_are_reported_distinctly() {
    if !kvm_available() {
        return;
    }

    // Part 1: bare-metal ELFs exercise reset (port 0x64 = 0xfe) and ACPI PM1a_CNT S5
    // power-off (port 0x604 = (5 << 10) | (1 << 13) = 0x3400) directly, even without a fixture.
    let reset_exit = {
        let mut a = Asm64::new();
        a.emit_kbd_reset();
        let elf = build_elf64(
            0x10_0000,
            &[ElfPhdrSpec {
                p_offset: 0x200,
                p_paddr: 0x10_0000,
                p_filesz: a.0.len() as u64,
                p_memsz: 0x1000,
            }],
            &[(0x200, &a.0)],
        );
        let mut machine = X86_64Machine::start(
            MachineConfig {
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
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut Cursor::new(elf),
        )
        .expect("start reset guest");

        let exit = machine.wait_exit(Instant::now() + FAULT_DEADLINE);
        assert_eq!(
            exit,
            Some(MachineExit::Reset),
            "keyboard controller 0xfe write must end with MachineExit::Reset"
        );
        exit
    };

    let poweroff_exit = {
        let mut a = Asm64::new();
        // SLP_TYP=5 without SLP_EN (0x1401) must not power off.
        a.mov_dx_imm16(0x604);
        a.mov_ax_imm16(0x1401);
        a.out_dx_ax();
        a.emit_serial_byte(b'A');
        // SLP_EN without SLP_TYP=5 (0x2001) must not power off.
        a.mov_dx_imm16(0x604);
        a.mov_ax_imm16(0x2001);
        a.out_dx_ax();
        a.emit_serial_byte(b'B');
        // SLP_TYP=5 with SLP_EN (0x3401) must power off.
        a.mov_dx_imm16(0x604);
        a.mov_ax_imm16(0x3401);
        a.out_dx_ax();
        a.push(&[0xf4]); // hlt

        let elf = build_elf64(
            0x10_0000,
            &[ElfPhdrSpec {
                p_offset: 0x200,
                p_paddr: 0x10_0000,
                p_filesz: a.0.len() as u64,
                p_memsz: 0x1000,
            }],
            &[(0x200, &a.0)],
        );
        let mut machine = X86_64Machine::start(
            MachineConfig {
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
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut Cursor::new(elf),
        )
        .expect("start poweroff guest");

        let exit = machine.wait_exit(Instant::now() + FAULT_DEADLINE);
        assert_eq!(
            exit,
            Some(MachineExit::PowerOff),
            "ACPI PM1a_CNT S5 write must end with MachineExit::PowerOff"
        );
        assert_eq!(
            machine.serial_output().snapshot(),
            b"AB",
            "non-S5/no-enable PM1a_CNT writes must not exit before S5 write"
        );
        exit
    };
    assert_ne!(reset_exit, poweroff_exit);

    // Part 2: Linux guest fixture poweroff and reboot over the virtio console.
    let Some((vmlinux_path, rootfs_path)) = locate_fixture() else {
        return;
    };

    for (tag, cmd, expected_exit) in [
        ("poweroff", "poweroff -f\n", MachineExit::PowerOff),
        ("reboot", "reboot -f\n", MachineExit::Reset),
    ] {
        let (_tmp, rootfs_file) = copy_rootfs(&rootfs_path, tag);
        let backend = FileBlockBackend::new(rootfs_file).expect("FileBlockBackend::new");
        let block =
            Block::new(Box::new(backend) as Box<dyn BlockBackend>, false, 256).expect("Block::new");
        let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");

        let t0 = Instant::now();
        let mut machine = X86_64Machine::start(
            MachineConfig {
                ram_bytes: GUEST_RAM_BYTES,
                vcpus: 1,
                initrd: None,
                extra_cmdline: String::from("init=/sbin/vivid-init"),
                console: ConsoleConfig {
                    output_capacity: 64 * 1024,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: Some(block),
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut kernel,
        )
        .expect("X86_64Machine::start");

        if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + BOOT_DEADLINE) {
            guest_failure(machine, "guest did not print VIVID-FIXTURE-READY");
        }
        let deadline = Instant::now() + BOOT_DEADLINE;
        if !wait_console_after(&machine, b"VIVID-FIXTURE-READY", b"# ", deadline) {
            guest_failure(machine, "guest shell prompt did not appear");
        }
        let exit_deadline = Instant::now() + RESET_DEADLINE;
        write_all_console_input(&machine, cmd.as_bytes(), exit_deadline);
        let exit = machine.wait_exit(exit_deadline);
        if exit != Some(expected_exit.clone()) {
            guest_failure(
                machine,
                &format!("command {cmd:?} did not produce {expected_exit:?} (got {exit:?})"),
            );
        }
        machine.stop();
    }
}

#[test]
fn fatal_guest_exit_and_malformed_kernel_image_end_with_an_error() {
    if !kvm_available() {
        return;
    }

    // 1. Hand-written image that immediately triple-faults (`ud2` with unpopulated IDT).
    {
        let code: [u8; 3] = [0x0f, 0x0b, 0xf4]; // ud2; hlt
        let elf = build_elf64(
            0x10_0000,
            &[ElfPhdrSpec {
                p_offset: 0x200,
                p_paddr: 0x10_0000,
                p_filesz: code.len() as u64,
                p_memsz: 0x1000,
            }],
            &[(0x200, &code)],
        );
        let mut machine = X86_64Machine::start(
            MachineConfig {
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
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut Cursor::new(elf),
        )
        .expect("start triple-fault guest");

        let exit = machine.wait_exit(Instant::now() + FAULT_DEADLINE);
        assert_eq!(
            exit,
            Some(MachineExit::Error {
                vcpu: 0,
                exit: FatalExit::VmExit(VmExit::SystemEvent(SystemEvent::Crash)),
            }),
            "triple-faulting guest must end with a crash error on vCPU 0"
        );
    }

    // 2. Segment outside guest RAM.
    {
        let elf = build_elf64(
            MIN_RAM_BYTES,
            &[ElfPhdrSpec {
                p_offset: 0x200,
                p_paddr: MIN_RAM_BYTES,
                p_filesz: 4,
                p_memsz: 0x1000,
            }],
            &[(0x200, &[0x90; 4])],
        );
        let err = X86_64Machine::start(
            MachineConfig {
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
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut Cursor::new(elf),
        )
        .err()
        .expect("segment outside RAM must fail before any vCPU runs");
        assert_eq!(
            err,
            Error::KernelOutsideRam {
                kernel_start: MIN_RAM_BYTES,
                kernel_end: MIN_RAM_BYTES + 0x1000,
            }
        );
    }

    // 3. Overlapping segments.
    {
        let elf = build_elf64(
            0x10_0000,
            &[
                ElfPhdrSpec {
                    p_offset: 0x200,
                    p_paddr: 0x10_0000,
                    p_filesz: 4,
                    p_memsz: 0x2000,
                },
                ElfPhdrSpec {
                    p_offset: 0x200,
                    p_paddr: 0x10_1000,
                    p_filesz: 4,
                    p_memsz: 0x2000,
                },
            ],
            &[(0x200, &[0x90; 4])],
        );
        let err = X86_64Machine::start(
            MachineConfig {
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
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut Cursor::new(elf),
        )
        .err()
        .expect("overlapping segments must fail before any vCPU runs");
        assert_eq!(err, Error::ElfOverlappingSegments);
    }

    // 4. Segment below 1 MiB (overlapping boot data).
    {
        let elf = build_elf64(
            0x7000,
            &[ElfPhdrSpec {
                p_offset: 0x200,
                p_paddr: 0x7000,
                p_filesz: 4,
                p_memsz: 0x1000,
            }],
            &[(0x200, &[0x90; 4])],
        );
        let err = X86_64Machine::start(
            MachineConfig {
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
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut Cursor::new(elf),
        )
        .err()
        .expect("segment below 1 MiB must fail before any vCPU runs");
        assert_eq!(
            err,
            Error::ElfSegmentBelowLowest {
                paddr: 0x7000,
                lowest: 0x10_0000,
            }
        );
    }

    // 5. Segment whose p_paddr + p_memsz overflows u64.
    {
        let elf = build_elf64(
            u64::MAX - 0x100,
            &[ElfPhdrSpec {
                p_offset: 0x200,
                p_paddr: u64::MAX - 0x100,
                p_filesz: 4,
                p_memsz: 0x1000,
            }],
            &[(0x200, &[0x90; 4])],
        );
        let err = X86_64Machine::start(
            MachineConfig {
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
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut Cursor::new(elf),
        )
        .err()
        .expect("overflowing segment address must fail before any vCPU runs");
        assert_eq!(err, Error::ElfArithmeticOverflow);
    }
}
