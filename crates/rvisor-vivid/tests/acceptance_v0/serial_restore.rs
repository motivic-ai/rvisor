use std::fs::{File, OpenOptions};
use std::io::{Cursor, Seek as _, SeekFrom};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_vivid::console;
use rvisor_vivid::mmio::{
    REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL, REG_QUEUE_DESC_HIGH, REG_QUEUE_DESC_LOW,
    REG_QUEUE_DEVICE_HIGH, REG_QUEUE_DEVICE_LOW, REG_QUEUE_DRIVER_HIGH, REG_QUEUE_DRIVER_LOW,
    REG_QUEUE_NOTIFY, REG_QUEUE_NUM, REG_QUEUE_READY, REG_QUEUE_SEL, REG_STATUS,
    STATUS_ACKNOWLEDGE, STATUS_DRIVER, STATUS_DRIVER_OK, STATUS_FEATURES_OK,
};
use rvisor_vivid::queue::VIRTQ_DESC_F_WRITE;
use rvisor_vivid::x86_64::layout::virtio_mmio_addr;
use rvisor_vivid::x86_64::{ConsoleConfig, MachineConfig, MachineExit, X86_64Machine};
use rvisor_vivid::{EM_X86_64, GuestAddress};

use crate::helpers::temp_dir;
use crate::x86_helpers::kvm_available;

const DEADLINE: Duration = Duration::from_secs(10);
const MIN_RAM_BYTES: u64 = 32 * 1024 * 1024;
const EXPECTED_DLL: u8 = 0x34;
const EXPECTED_DLM: u8 = 0x12;
const EXPECTED_IER: u8 = 0x09;
const EXPECTED_IIR: u8 = 0xc1;
const EXPECTED_LCR: u8 = 0x1b;
const EXPECTED_MCR: u8 = 0x15;
const EXPECTED_MSR: u8 = 0x60;
const EXPECTED_SCR: u8 = 0xee;

struct MachineGuard(Option<X86_64Machine>);

impl MachineGuard {
    fn new(machine: X86_64Machine) -> Self {
        Self(Some(machine))
    }

    fn as_ref(&self) -> &X86_64Machine {
        self.0.as_ref().expect("machine still alive")
    }

    fn as_mut(&mut self) -> &mut X86_64Machine {
        self.0.as_mut().expect("machine still alive")
    }

    fn stop(mut self) -> MachineExit {
        self.0.take().expect("machine still alive").stop()
    }
}

impl Drop for MachineGuard {
    fn drop(&mut self) {
        if let Some(mut machine) = self.0.take() {
            let _ = machine.stop();
        }
    }
}

fn push_mov_m32_rax_disp_imm32(code: &mut Vec<u8>, disp: u32, imm: u32) {
    code.extend_from_slice(&[0xc7, 0x80]);
    code.extend_from_slice(&disp.to_le_bytes());
    code.extend_from_slice(&imm.to_le_bytes());
}

fn push_out_imm8(code: &mut Vec<u8>, port: u16, val: u8) {
    code.extend_from_slice(&[0x66, 0xba]);
    code.extend_from_slice(&port.to_le_bytes());
    code.extend_from_slice(&[0xb0, val, 0xee]);
}

fn push_in_store_rdi(code: &mut Vec<u8>, port: u16, offset: u8) {
    code.extend_from_slice(&[0x66, 0xba]);
    code.extend_from_slice(&port.to_le_bytes());
    code.extend_from_slice(&[0xec, 0x88, 0x47, offset]);
}

fn build_serial_guest_elf(con_base: u64) -> (Vec<u8>, u64) {
    const SEG_BASE: u64 = 0x20_0000;
    const SEG_LEN: usize = 0x9000;
    const CODE_OFF: usize = 0x0000;
    const PML4_OFF: usize = 0x1000;
    const PDPT_OFF: usize = 0x2000;
    const PD0_OFF: usize = 0x3000;
    const PD3_OFF: usize = 0x4000;
    const DATA_OFF: usize = 0x5000;
    const RX_DESC_OFF: usize = 0x6000;
    const RX_AVAIL_OFF: usize = 0x7000;
    const RX_USED_OFF: usize = 0x8000;

    const CODE_ADDR: u64 = SEG_BASE + CODE_OFF as u64;
    const PML4_ADDR: u64 = SEG_BASE + PML4_OFF as u64;
    const PDPT_ADDR: u64 = SEG_BASE + PDPT_OFF as u64;
    const PD0_ADDR: u64 = SEG_BASE + PD0_OFF as u64;
    const PD3_ADDR: u64 = SEG_BASE + PD3_OFF as u64;
    const READY_ADDR: u64 = SEG_BASE + DATA_OFF as u64;
    const REPORT_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x10;
    const HEX_TABLE_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x20;
    const RX_BUF_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x100;
    const RX_DESC_ADDR: u64 = SEG_BASE + RX_DESC_OFF as u64;
    const RX_AVAIL_ADDR: u64 = SEG_BASE + RX_AVAIL_OFF as u64;
    const RX_USED_ADDR: u64 = SEG_BASE + RX_USED_OFF as u64;
    const Q_SIZE: u32 = console::DEFAULT_INPUT_QUEUE_SIZE as u32;

    let mut seg = vec![0u8; SEG_LEN];
    seg[PML4_OFF..PML4_OFF + 8].copy_from_slice(&(PDPT_ADDR | 0x3).to_le_bytes());
    seg[PDPT_OFF..PDPT_OFF + 8].copy_from_slice(&(PD0_ADDR | 0x3).to_le_bytes());
    seg[PDPT_OFF + 3 * 8..PDPT_OFF + 4 * 8].copy_from_slice(&(PD3_ADDR | 0x3).to_le_bytes());
    for i in 0u64..512 {
        let off0 = PD0_OFF + (i as usize) * 8;
        seg[off0..off0 + 8].copy_from_slice(&((i * (2 * 1024 * 1024)) | 0x83).to_le_bytes());
        let off3 = PD3_OFF + (i as usize) * 8;
        seg[off3..off3 + 8]
            .copy_from_slice(&((0xc000_0000 + i * (2 * 1024 * 1024)) | 0x93).to_le_bytes());
    }

    seg[DATA_OFF + 0x20..DATA_OFF + 0x30].copy_from_slice(b"0123456789abcdef");

    seg[RX_DESC_OFF..RX_DESC_OFF + 8].copy_from_slice(&RX_BUF_ADDR.to_le_bytes());
    seg[RX_DESC_OFF + 8..RX_DESC_OFF + 12].copy_from_slice(&16u32.to_le_bytes());
    seg[RX_DESC_OFF + 12..RX_DESC_OFF + 14].copy_from_slice(&VIRTQ_DESC_F_WRITE.to_le_bytes());
    seg[RX_AVAIL_OFF + 2..RX_AVAIL_OFF + 4].copy_from_slice(&1u16.to_le_bytes());

    let mut code = Vec::new();
    code.extend_from_slice(&[0x48, 0xb8]);
    code.extend_from_slice(&PML4_ADDR.to_le_bytes());
    code.extend_from_slice(&[0x0f, 0x22, 0xd8]); // mov cr3, rax

    code.extend_from_slice(&[0x48, 0xb8]);
    code.extend_from_slice(&con_base.to_le_bytes());
    push_mov_m32_rax_disp_imm32(&mut code, REG_STATUS as u32, 0);
    push_mov_m32_rax_disp_imm32(&mut code, REG_STATUS as u32, STATUS_ACKNOWLEDGE);
    push_mov_m32_rax_disp_imm32(
        &mut code,
        REG_STATUS as u32,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER,
    );
    push_mov_m32_rax_disp_imm32(&mut code, REG_DRIVER_FEATURES_SEL as u32, 0);
    push_mov_m32_rax_disp_imm32(&mut code, REG_DRIVER_FEATURES as u32, 0);
    push_mov_m32_rax_disp_imm32(&mut code, REG_DRIVER_FEATURES_SEL as u32, 1);
    push_mov_m32_rax_disp_imm32(&mut code, REG_DRIVER_FEATURES as u32, 1);
    push_mov_m32_rax_disp_imm32(
        &mut code,
        REG_STATUS as u32,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
    );
    push_mov_m32_rax_disp_imm32(&mut code, REG_QUEUE_SEL as u32, 0);
    push_mov_m32_rax_disp_imm32(&mut code, REG_QUEUE_NUM as u32, Q_SIZE);
    push_mov_m32_rax_disp_imm32(&mut code, REG_QUEUE_DESC_LOW as u32, RX_DESC_ADDR as u32);
    push_mov_m32_rax_disp_imm32(
        &mut code,
        REG_QUEUE_DESC_HIGH as u32,
        (RX_DESC_ADDR >> 32) as u32,
    );
    push_mov_m32_rax_disp_imm32(&mut code, REG_QUEUE_DRIVER_LOW as u32, RX_AVAIL_ADDR as u32);
    push_mov_m32_rax_disp_imm32(
        &mut code,
        REG_QUEUE_DRIVER_HIGH as u32,
        (RX_AVAIL_ADDR >> 32) as u32,
    );
    push_mov_m32_rax_disp_imm32(&mut code, REG_QUEUE_DEVICE_LOW as u32, RX_USED_ADDR as u32);
    push_mov_m32_rax_disp_imm32(
        &mut code,
        REG_QUEUE_DEVICE_HIGH as u32,
        (RX_USED_ADDR >> 32) as u32,
    );
    push_mov_m32_rax_disp_imm32(&mut code, REG_QUEUE_READY as u32, 1);
    push_mov_m32_rax_disp_imm32(
        &mut code,
        REG_STATUS as u32,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
    );
    push_mov_m32_rax_disp_imm32(&mut code, REG_QUEUE_NOTIFY as u32, 0);

    // Put every saved 8250 field into a non-reset state before pausing.
    push_out_imm8(&mut code, 0x3fb, 0x80 | EXPECTED_LCR);
    push_out_imm8(&mut code, 0x3f8, EXPECTED_DLL);
    push_out_imm8(&mut code, 0x3f9, EXPECTED_DLM);
    push_out_imm8(&mut code, 0x3fb, EXPECTED_LCR);
    push_out_imm8(&mut code, 0x3f9, EXPECTED_IER);
    push_out_imm8(&mut code, 0x3fa, 0x01);
    push_out_imm8(&mut code, 0x3fc, EXPECTED_MCR);
    push_out_imm8(&mut code, 0x3ff, EXPECTED_SCR);

    code.extend_from_slice(&[0x48, 0xb8]);
    code.extend_from_slice(&READY_ADDR.to_le_bytes());
    code.extend_from_slice(&[0x48, 0xc7, 0x00, 0x01, 0x00, 0x00, 0x00]); // mov qword [rax], 1

    code.extend_from_slice(&[0x48, 0xb8]);
    code.extend_from_slice(&(RX_USED_ADDR + 2).to_le_bytes());
    code.extend_from_slice(&[0x66, 0x83, 0x38, 0x00, 0x74, 0xfa]); // wait for RX used.idx != 0

    // Capture restored 8250 registers before clearing DLAB/LOOP to transmit.
    code.extend_from_slice(&[0x48, 0xbf]);
    code.extend_from_slice(&REPORT_ADDR.to_le_bytes());
    push_in_store_rdi(&mut code, 0x3fb, 0);
    push_in_store_rdi(&mut code, 0x3f9, 1);
    push_in_store_rdi(&mut code, 0x3fa, 2);
    push_in_store_rdi(&mut code, 0x3fc, 3);
    push_in_store_rdi(&mut code, 0x3fe, 4);
    push_in_store_rdi(&mut code, 0x3ff, 5);
    push_out_imm8(&mut code, 0x3f8, b'X'); // suppressed while MCR.LOOP is set
    push_out_imm8(&mut code, 0x3fb, 0x83);
    push_in_store_rdi(&mut code, 0x3f8, 6);
    push_in_store_rdi(&mut code, 0x3f9, 7);

    push_out_imm8(&mut code, 0x3fb, 0x03);
    push_out_imm8(&mut code, 0x3fc, 0x00);

    code.extend_from_slice(&[0x66, 0xba, 0xf8, 0x03]); // mov dx, 0x3f8
    for &b in b"S8250:" {
        code.extend_from_slice(&[0xb0, b, 0xee]);
    }

    code.extend_from_slice(&[0x48, 0xbe]);
    code.extend_from_slice(&HEX_TABLE_ADDR.to_le_bytes());
    code.extend_from_slice(&[0x31, 0xc9]); // xor ecx, ecx
    let loop_start = code.len();
    code.extend_from_slice(&[
        0x0f, 0xb6, 0x04, 0x0f, // movzx eax, byte ptr [rdi + rcx]
        0xc1, 0xe8, 0x04, // shr eax, 4
        0x8a, 0x04, 0x06, // mov al, byte ptr [rsi + rax]
        0xee, // out dx, al
        0x0f, 0xb6, 0x04, 0x0f, // movzx eax, byte ptr [rdi + rcx]
        0x83, 0xe0, 0x0f, // and eax, 0x0f
        0x8a, 0x04, 0x06, // mov al, byte ptr [rsi + rax]
        0xee, // out dx, al
        0x48, 0xff, 0xc1, // inc rcx
        0x48, 0x83, 0xf9, 0x08, // cmp rcx, 8
    ]);
    let rel = i8::try_from(loop_start as isize - (code.len() as isize + 2)).expect("rel8");
    code.extend_from_slice(&[0x72, rel as u8]); // jb loop_start
    code.extend_from_slice(&[0xb0, b'\n', 0xee, 0xfa, 0xf4, 0xeb, 0xfd]);

    assert!(code.len() <= 0x1000, "code size {}", code.len());
    seg[CODE_OFF..CODE_OFF + code.len()].copy_from_slice(&code);

    const EHDR_SIZE: usize = 64;
    const PHDR_SIZE: usize = 56;
    const PAYLOAD_OFF: usize = 0x200;
    let mut elf = vec![0u8; PAYLOAD_OFF + seg.len()];
    elf[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
    elf[4] = 2;
    elf[5] = 1;
    elf[6] = 1;
    elf[16..18].copy_from_slice(&2u16.to_le_bytes());
    elf[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
    elf[20..24].copy_from_slice(&1u32.to_le_bytes());
    elf[24..32].copy_from_slice(&CODE_ADDR.to_le_bytes());
    elf[32..40].copy_from_slice(&(EHDR_SIZE as u64).to_le_bytes());
    elf[52..54].copy_from_slice(&(EHDR_SIZE as u16).to_le_bytes());
    elf[54..56].copy_from_slice(&(PHDR_SIZE as u16).to_le_bytes());
    elf[56..58].copy_from_slice(&1u16.to_le_bytes());
    elf[EHDR_SIZE..EHDR_SIZE + 4].copy_from_slice(&1u32.to_le_bytes());
    elf[EHDR_SIZE + 8..EHDR_SIZE + 16].copy_from_slice(&(PAYLOAD_OFF as u64).to_le_bytes());
    elf[EHDR_SIZE + 16..EHDR_SIZE + 24].copy_from_slice(&SEG_BASE.to_le_bytes());
    elf[EHDR_SIZE + 24..EHDR_SIZE + 32].copy_from_slice(&SEG_BASE.to_le_bytes());
    elf[EHDR_SIZE + 32..EHDR_SIZE + 40].copy_from_slice(&(seg.len() as u64).to_le_bytes());
    elf[EHDR_SIZE + 40..EHDR_SIZE + 48].copy_from_slice(&(seg.len() as u64).to_le_bytes());
    elf[PAYLOAD_OFF..PAYLOAD_OFF + seg.len()].copy_from_slice(&seg);

    (elf, READY_ADDR)
}

fn decode_hex_bytes(hex: &[u8]) -> Vec<u8> {
    let (pairs, rem) = hex.as_chunks::<2>();
    assert!(rem.is_empty(), "odd hex length: {hex:?}");
    pairs
        .iter()
        .map(|pair| {
            let s = std::str::from_utf8(pair).expect("hex ascii");
            u8::from_str_radix(s, 16).expect("hex byte")
        })
        .collect()
}

#[test]
fn restore_keeps_serial_8250_register_state() {
    if !kvm_available() {
        return;
    }
    let con_base = virtio_mmio_addr(0).expect("console mmio").raw();
    let (elf, ready_addr) = build_serial_guest_elf(con_base);
    let dir = temp_dir("serial8250-restore");
    let ram_path = dir.path().join("ram.bin");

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

    let mut machine = MachineGuard::new(
        X86_64Machine::start(make_cfg(), &mut Cursor::new(elf)).expect("start serial guest"),
    );

    let ready_deadline = Instant::now() + DEADLINE;
    loop {
        let mut flag = [0u8; 8];
        machine
            .as_ref()
            .read_guest_memory(GuestAddress(ready_addr), &mut flag)
            .expect("read ready flag");
        if u64::from_le_bytes(flag) == 1 {
            break;
        }
        assert!(
            Instant::now() < ready_deadline,
            "guest did not finish programming 8250 registers before deadline"
        );
        thread::sleep(Duration::from_millis(1));
    }

    machine.as_mut().pause().expect("pause serial guest");
    let state = machine.as_ref().save_state().expect("save_state");
    let mut ram_file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&ram_path)
        .expect("create ram.bin");
    machine.as_ref().save_ram(&mut ram_file).expect("save_ram");
    assert_eq!(machine.stop(), MachineExit::Stopped);

    ram_file.seek(SeekFrom::Start(0)).expect("rewind ram.bin");
    let mut ram_reader: File = ram_file;
    let restored = MachineGuard::new(
        X86_64Machine::restore(make_cfg(), &state, &mut ram_reader)
            .expect("restore serial guest")
            .start()
            .expect("start restored serial guest"),
    );

    assert_eq!(restored.as_ref().write_console_input(b"G"), 1);
    let report_deadline = Instant::now() + DEADLINE;
    assert!(
        restored.as_ref().wait_serial(b"\n", report_deadline),
        "restored guest did not emit 8250 report; got {:?}",
        String::from_utf8_lossy(&restored.as_ref().serial_output().snapshot())
    );

    let out = restored.as_ref().serial_output().snapshot();
    assert_eq!(restored.stop(), MachineExit::Stopped);

    let line = std::str::from_utf8(&out).expect("utf-8 serial report");
    let hex = line
        .strip_prefix("S8250:")
        .and_then(|s| s.strip_suffix('\n'))
        .unwrap_or_else(|| panic!("unexpected serial report framing: {line:?}"));
    let regs = decode_hex_bytes(hex.as_bytes());
    assert_eq!(
        regs.len(),
        8,
        "expected 8 reported register bytes: {line:?}"
    );
    assert_eq!(regs[0], EXPECTED_LCR, "LCR mismatch");
    assert_eq!(regs[1], EXPECTED_IER, "IER mismatch");
    assert_eq!(regs[2], EXPECTED_IIR, "IIR (FIFO enable) mismatch");
    assert_eq!(regs[3], EXPECTED_MCR, "MCR mismatch");
    assert_eq!(regs[4], EXPECTED_MSR, "MSR (loopback from MCR) mismatch");
    assert_eq!(regs[5], EXPECTED_SCR, "SCR mismatch");
    assert_eq!(regs[6], EXPECTED_DLL, "DLL mismatch");
    assert_eq!(regs[7], EXPECTED_DLM, "DLM mismatch");
}
