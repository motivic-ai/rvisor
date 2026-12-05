use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor};
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_core::PlatformError;
use rvisor_kernel_platform::kvm::x86_64::{X86_64, X86_64VcpuConfig, X86_64VmConfig};
use rvisor_kernel_platform::{Kvm, MachineArch as _};
use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
use rvisor_vivid::console;
use rvisor_vivid::mmio::{
    REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL, REG_QUEUE_DESC_HIGH, REG_QUEUE_DESC_LOW,
    REG_QUEUE_DEVICE_HIGH, REG_QUEUE_DEVICE_LOW, REG_QUEUE_DRIVER_HIGH, REG_QUEUE_DRIVER_LOW,
    REG_QUEUE_NUM, REG_QUEUE_READY, REG_QUEUE_SEL, REG_STATUS, STATUS_ACKNOWLEDGE, STATUS_DRIVER,
    STATUS_DRIVER_OK, STATUS_FEATURES_OK,
};
use rvisor_vivid::x86_64::layout::LAPIC_ADDR;
use rvisor_vivid::x86_64::{
    ConsoleConfig, ExtraDevices, MachineConfig, MachineExit, X86_64Machine,
};
use rvisor_vivid::{EM_X86_64, GuestAddress};
use tempfile::TempDir;

use crate::helpers::temp_dir;

pub(crate) const BOOT_DEADLINE: Duration = Duration::from_secs(30);
pub(crate) const RESET_DEADLINE: Duration = Duration::from_secs(30);
pub(crate) const FAULT_DEADLINE: Duration = Duration::from_secs(10);
pub(crate) const GUEST_RAM_BYTES: u64 = 256 * 1024 * 1024;
pub(crate) const MIN_RAM_BYTES: u64 = 32 * 1024 * 1024;

pub(crate) fn kvm_available() -> bool {
    match Kvm::open() {
        Ok(_) => true,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping Vivid KVM test: /dev/kvm is not available on this host");
            false
        }
        Err(err) => panic!("unexpected Kvm::open() error: {err:?}"),
    }
}

pub(crate) fn locate_fixture() -> Option<(PathBuf, PathBuf)> {
    if let Some(dir) = std::env::var_os("RVISOR_VIVID_FIXTURE") {
        let base = PathBuf::from(dir);
        let vmlinux = base.join("vmlinux");
        let rootfs = base.join("rootfs.ext4");
        assert!(
            vmlinux.is_file(),
            "RVISOR_VIVID_FIXTURE is set, but {} does not exist",
            vmlinux.display()
        );
        assert!(
            rootfs.is_file(),
            "RVISOR_VIVID_FIXTURE is set, but {} does not exist",
            rootfs.display()
        );
        return Some((vmlinux, rootfs));
    }
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/fixtures/x86_64-vivid");
    let vmlinux = base.join("vmlinux");
    let rootfs = base.join("rootfs.ext4");
    if vmlinux.is_file() && rootfs.is_file() {
        Some((vmlinux, rootfs))
    } else {
        eprintln!(
            "skipping Vivid boot test: RVISOR_VIVID_FIXTURE is unset and {} does not exist",
            base.display()
        );
        None
    }
}

pub(crate) fn copy_rootfs(fixture_rootfs: &Path, tag: &str) -> (TempDir, File) {
    let dir = temp_dir(tag);
    let dst = dir.path().join("rootfs.ext4");
    fs::copy(fixture_rootfs, &dst).expect("copy rootfs.ext4 into temp dir");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&dst)
        .expect("open private rootfs copy");
    (dir, file)
}

pub(crate) struct ElfPhdrSpec {
    pub(crate) p_offset: u64,
    pub(crate) p_paddr: u64,
    pub(crate) p_filesz: u64,
    pub(crate) p_memsz: u64,
}

pub(crate) fn build_elf64(
    entry: u64,
    phdrs: &[ElfPhdrSpec],
    payload: &[(usize, &[u8])],
) -> Vec<u8> {
    const EHDR_SIZE: usize = 64;
    const PHDR_SIZE: usize = 56;
    let mut len = EHDR_SIZE + phdrs.len() * PHDR_SIZE;
    for &(off, bytes) in payload {
        len = len.max(off + bytes.len());
    }
    let mut img = vec![0u8; len];
    img[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
    img[4] = 2; // ELFCLASS64
    img[5] = 1; // ELFDATA2LSB
    img[6] = 1; // EV_CURRENT
    img[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    img[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
    img[20..24].copy_from_slice(&1u32.to_le_bytes());
    img[24..32].copy_from_slice(&entry.to_le_bytes());
    img[32..40].copy_from_slice(&(EHDR_SIZE as u64).to_le_bytes());
    img[52..54].copy_from_slice(&(EHDR_SIZE as u16).to_le_bytes());
    img[54..56].copy_from_slice(&(PHDR_SIZE as u16).to_le_bytes());
    img[56..58].copy_from_slice(&(phdrs.len() as u16).to_le_bytes());

    for (i, p) in phdrs.iter().enumerate() {
        let base = EHDR_SIZE + i * PHDR_SIZE;
        img[base..base + 4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
        img[base + 8..base + 16].copy_from_slice(&p.p_offset.to_le_bytes());
        img[base + 16..base + 24].copy_from_slice(&p.p_paddr.to_le_bytes());
        img[base + 24..base + 32].copy_from_slice(&p.p_paddr.to_le_bytes());
        img[base + 32..base + 40].copy_from_slice(&p.p_filesz.to_le_bytes());
        img[base + 40..base + 48].copy_from_slice(&p.p_memsz.to_le_bytes());
    }
    for &(off, bytes) in payload {
        img[off..off + bytes.len()].copy_from_slice(bytes);
    }
    img
}

pub(crate) struct Asm64(pub(crate) Vec<u8>);

impl Asm64 {
    pub(crate) fn new() -> Self {
        Self(Vec::new())
    }

    pub(crate) fn pos(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }

    pub(crate) fn mov_rax_imm64(&mut self, val: u64) {
        self.push(&[0x48, 0xb8]);
        self.push(&val.to_le_bytes());
    }

    pub(crate) fn mov_rcx_imm64(&mut self, val: u64) {
        self.push(&[0x48, 0xb9]);
        self.push(&val.to_le_bytes());
    }

    pub(crate) fn mov_rdx_imm64(&mut self, val: u64) {
        self.push(&[0x48, 0xba]);
        self.push(&val.to_le_bytes());
    }

    pub(crate) fn mov_rsi_imm64(&mut self, val: u64) {
        self.push(&[0x48, 0xbe]);
        self.push(&val.to_le_bytes());
    }

    pub(crate) fn mov_cr3_rax(&mut self) {
        self.push(&[0x0f, 0x22, 0xd8]);
    }

    pub(crate) fn lidt_rax(&mut self) {
        self.push(&[0x0f, 0x01, 0x18]);
    }

    pub(crate) fn mov_dx_imm16(&mut self, val: u16) {
        self.push(&[0x66, 0xba]);
        self.push(&val.to_le_bytes());
    }

    pub(crate) fn mov_al_imm8(&mut self, val: u8) {
        self.push(&[0xb0, val]);
    }

    pub(crate) fn mov_ax_imm16(&mut self, val: u16) {
        self.push(&[0x66, 0xb8]);
        self.push(&val.to_le_bytes());
    }

    pub(crate) fn out_dx_al(&mut self) {
        self.push(&[0xee]);
    }

    pub(crate) fn out_dx_ax(&mut self) {
        self.push(&[0x66, 0xef]);
    }

    pub(crate) fn out_imm8_al(&mut self, port: u8) {
        self.push(&[0xe6, port]);
    }

    pub(crate) fn emit_serial_byte(&mut self, byte: u8) {
        self.mov_dx_imm16(0x3f8);
        self.mov_al_imm8(byte);
        self.out_dx_al();
    }

    pub(crate) fn mov_m32_rax_disp_imm32(&mut self, disp: u32, val: u32) {
        self.push(&[0xc7, 0x80]);
        self.push(&disp.to_le_bytes());
        self.push(&val.to_le_bytes());
    }

    pub(crate) fn mov_eax_m32_rcx_disp(&mut self, disp: u32) {
        self.push(&[0x8b, 0x81]);
        self.push(&disp.to_le_bytes());
    }

    pub(crate) fn mov_m32_rcx_disp_eax(&mut self, disp: u32) {
        self.push(&[0x89, 0x81]);
        self.push(&disp.to_le_bytes());
    }

    pub(crate) fn mov_m32_rdx_eax(&mut self) {
        self.push(&[0x89, 0x02]);
    }

    pub(crate) fn mov_m64_rdx_imm32(&mut self, val: u32) {
        self.push(&[0x48, 0xc7, 0x02]);
        self.push(&val.to_le_bytes());
    }

    pub(crate) fn cmp_m64_rdx_imm8(&mut self, val: u8) {
        self.push(&[0x48, 0x83, 0x3a, val]);
    }

    pub(crate) fn cmp_m16_rax_imm8(&mut self, val: u8) {
        self.push(&[0x66, 0x83, 0x38, val]);
    }

    pub(crate) fn cmp_m8_rax_imm8(&mut self, val: u8) {
        self.push(&[0x80, 0x38, val]);
    }

    pub(crate) fn test_al_imm8(&mut self, mask: u8) {
        self.push(&[0xa8, mask]);
    }

    pub(crate) fn mov_al_m8_rsi(&mut self) {
        self.push(&[0x8a, 0x06]);
    }

    pub(crate) fn inc_rsi(&mut self) {
        self.push(&[0x48, 0xff, 0xc6]);
    }

    pub(crate) fn dec_rcx(&mut self) {
        self.push(&[0x48, 0xff, 0xc9]);
    }

    pub(crate) fn je_placeholder(&mut self) -> usize {
        self.push(&[0x0f, 0x84, 0, 0, 0, 0]);
        self.pos() - 4
    }

    pub(crate) fn jne_placeholder(&mut self) -> usize {
        self.push(&[0x0f, 0x85, 0, 0, 0, 0]);
        self.pos() - 4
    }

    pub(crate) fn jmp_placeholder(&mut self) -> usize {
        self.push(&[0xe9, 0, 0, 0, 0]);
        self.pos() - 4
    }

    pub(crate) fn jmp_back(&mut self, target: usize) {
        self.push(&[0xe9]);
        let next_pos = self.pos() + 4;
        let rel = i32::try_from(target as isize - next_pos as isize).expect("rel32");
        self.push(&rel.to_le_bytes());
    }

    pub(crate) fn jne_back(&mut self, target: usize) {
        self.push(&[0x0f, 0x85]);
        let next_pos = self.pos() + 4;
        let rel = i32::try_from(target as isize - next_pos as isize).expect("rel32");
        self.push(&rel.to_le_bytes());
    }

    pub(crate) fn je_back(&mut self, target: usize) {
        self.push(&[0x0f, 0x84]);
        let next_pos = self.pos() + 4;
        let rel = i32::try_from(target as isize - next_pos as isize).expect("rel32");
        self.push(&rel.to_le_bytes());
    }

    pub(crate) fn jb_back(&mut self, target: usize) {
        self.push(&[0x0f, 0x82]);
        let next_pos = self.pos() + 4;
        let rel = i32::try_from(target as isize - next_pos as isize).expect("rel32");
        self.push(&rel.to_le_bytes());
    }

    pub(crate) fn inc_m64_rax(&mut self) {
        self.push(&[0x48, 0xff, 0x00]);
    }

    pub(crate) fn inc_m64_rdx(&mut self) {
        self.push(&[0x48, 0xff, 0x02]);
    }

    pub(crate) fn mov_ax_m16_rcx(&mut self) {
        self.push(&[0x66, 0x8b, 0x01]);
    }

    pub(crate) fn mov_bx_m16_rdx(&mut self) {
        self.push(&[0x66, 0x8b, 0x1a]);
    }

    pub(crate) fn mov_m16_rdx_ax(&mut self) {
        self.push(&[0x66, 0x89, 0x02]);
    }

    pub(crate) fn sub_ax_bx(&mut self) {
        self.push(&[0x66, 0x29, 0xd8]);
    }

    pub(crate) fn movzx_rax_ax(&mut self) {
        self.push(&[0x48, 0x0f, 0xb7, 0xc0]);
    }

    pub(crate) fn cmp_eax_imm32(&mut self, val: u32) {
        self.push(&[0x3d]);
        self.push(&val.to_le_bytes());
    }

    pub(crate) fn jae_placeholder(&mut self) -> usize {
        self.push(&[0x0f, 0x83, 0, 0, 0, 0]);
        self.pos() - 4
    }

    pub(crate) fn mov_rdi_rax(&mut self) {
        self.push(&[0x48, 0x89, 0xc7]);
    }

    pub(crate) fn mov_rcx_rax(&mut self) {
        self.push(&[0x48, 0x89, 0xc1]);
    }

    pub(crate) fn mov_ax_bx(&mut self) {
        self.push(&[0x66, 0x89, 0xd8]);
    }

    pub(crate) fn cmp_ax_bx(&mut self) {
        self.push(&[0x66, 0x39, 0xd8]);
    }

    pub(crate) fn cmp_bx_di(&mut self) {
        self.push(&[0x66, 0x39, 0xfb]);
    }

    pub(crate) fn movzx_rax_bx(&mut self) {
        self.push(&[0x48, 0x0f, 0xb7, 0xc3]);
    }

    pub(crate) fn and_eax_imm8(&mut self, mask: u8) {
        self.push(&[0x83, 0xe0, mask]);
    }

    pub(crate) fn shl_rax_imm8(&mut self, shift: u8) {
        self.push(&[0x48, 0xc1, 0xe0, shift]);
    }

    pub(crate) fn add_rcx_rax(&mut self) {
        self.push(&[0x48, 0x01, 0xc1]);
    }

    pub(crate) fn add_rsi_rax(&mut self) {
        self.push(&[0x48, 0x01, 0xc6]);
    }

    pub(crate) fn test_rcx_rcx(&mut self) {
        self.push(&[0x48, 0x85, 0xc9]);
    }

    pub(crate) fn inc_bx(&mut self) {
        self.push(&[0x66, 0xff, 0xc3]);
    }

    pub(crate) fn add_m64_rdx_rax(&mut self) {
        self.push(&[0x48, 0x01, 0x02]);
    }

    pub(crate) fn patch(&mut self, fixup_pos: usize, target: usize) {
        let next_pos = fixup_pos + 4;
        let rel = i32::try_from(target as isize - next_pos as isize).expect("rel32");
        self.0[fixup_pos..fixup_pos + 4].copy_from_slice(&rel.to_le_bytes());
    }

    pub(crate) fn emit_apic_and_ioapic_setup(
        &mut self,
        pml4_addr: u64,
        idtr_addr: u64,
        lapic_base: u64,
        ioapic_base: u64,
        blk_irq_line: u32,
        irq_vector: u8,
    ) {
        self.mov_rax_imm64(pml4_addr);
        self.mov_cr3_rax();
        self.mov_rax_imm64(idtr_addr);
        self.lidt_rax();

        // Mask master and slave 8259 PICs so only IOAPIC/LAPIC delivers interrupts.
        self.mov_al_imm8(0xff);
        self.out_imm8_al(0x21);
        self.out_imm8_al(0xa1);

        // Enable Local APIC (SVR = 0x1ff, TPR = 0).
        self.mov_rax_imm64(lapic_base);
        self.mov_m32_rax_disp_imm32(0xf0, 0x1ff);
        self.mov_m32_rax_disp_imm32(0x80, 0);

        // Route block device's GSI (`blk_irq_line`) in IOAPIC to `irq_vector` on APIC ID 0.
        let redtbl_lo = 0x10 + 2 * blk_irq_line;
        let redtbl_hi = redtbl_lo + 1;
        self.mov_rax_imm64(ioapic_base);
        self.mov_m32_rax_disp_imm32(0x00, redtbl_hi);
        self.mov_m32_rax_disp_imm32(0x10, 0);
        self.mov_m32_rax_disp_imm32(0x00, redtbl_lo);
        self.mov_m32_rax_disp_imm32(0x10, u32::from(irq_vector));
    }

    pub(crate) fn emit_virtio_blk_bringup(
        &mut self,
        blk_base: u64,
        queue_num: u32,
        desc_addr: u64,
        avail_addr: u64,
        used_addr: u64,
    ) {
        self.mov_rax_imm64(blk_base);
        self.mov_m32_rax_disp_imm32(REG_STATUS as u32, 0);
        self.mov_m32_rax_disp_imm32(REG_STATUS as u32, STATUS_ACKNOWLEDGE);
        self.mov_m32_rax_disp_imm32(REG_STATUS as u32, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
        self.mov_m32_rax_disp_imm32(REG_DRIVER_FEATURES_SEL as u32, 0);
        self.mov_m32_rax_disp_imm32(REG_DRIVER_FEATURES as u32, 0);
        self.mov_m32_rax_disp_imm32(REG_DRIVER_FEATURES_SEL as u32, 1);
        self.mov_m32_rax_disp_imm32(REG_DRIVER_FEATURES as u32, 1); // VIRTIO_F_VERSION_1
        self.mov_m32_rax_disp_imm32(
            REG_STATUS as u32,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        );
        self.mov_m32_rax_disp_imm32(REG_QUEUE_SEL as u32, 0);
        self.mov_m32_rax_disp_imm32(REG_QUEUE_NUM as u32, queue_num);
        self.mov_m32_rax_disp_imm32(REG_QUEUE_DESC_LOW as u32, desc_addr as u32);
        self.mov_m32_rax_disp_imm32(REG_QUEUE_DESC_HIGH as u32, (desc_addr >> 32) as u32);
        self.mov_m32_rax_disp_imm32(REG_QUEUE_DRIVER_LOW as u32, avail_addr as u32);
        self.mov_m32_rax_disp_imm32(REG_QUEUE_DRIVER_HIGH as u32, (avail_addr >> 32) as u32);
        self.mov_m32_rax_disp_imm32(REG_QUEUE_DEVICE_LOW as u32, used_addr as u32);
        self.mov_m32_rax_disp_imm32(REG_QUEUE_DEVICE_HIGH as u32, (used_addr >> 32) as u32);
        self.mov_m32_rax_disp_imm32(REG_QUEUE_READY as u32, 1);
        self.mov_m32_rax_disp_imm32(
            REG_STATUS as u32,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        );
    }

    pub(crate) fn emit_kbd_reset(&mut self) {
        self.mov_al_imm8(0xfe);
        self.out_imm8_al(0x64);
        self.push(&[0xf4]); // hlt
    }

    // Writes a 16-byte 16-bit real-mode counter loop at `ap_code_addr` (page-aligned below
    // 1 MiB) that increments the 64-bit counter at `ap_code_addr + 0x10`, sends INIT + SIPI
    // to APIC ID 1, and waits until the AP counter is non-zero.
    pub(crate) fn emit_start_ap1_counter(&mut self, lapic_base: u64, ap_code_addr: u64) {
        assert_eq!(ap_code_addr & 0xfff, 0);
        let sipi_vec = u32::try_from(ap_code_addr >> 12).expect("SIPI vector");
        // 16-bit real-mode code at CS:0x0000:
        //   2e 66 83 06 10 00 01  -> add dword ptr cs:[0x0010], 1
        //   2e 66 83 16 14 00 00  -> adc dword ptr cs:[0x0014], 0
        //   eb f0                 -> jmp short -16
        const AP_CODE: [u8; 16] = [
            0x2e, 0x66, 0x83, 0x06, 0x10, 0x00, 0x01, 0x2e, 0x66, 0x83, 0x16, 0x14, 0x00, 0x00,
            0xeb, 0xf0,
        ];
        self.mov_rax_imm64(ap_code_addr);
        for (i, chunk) in AP_CODE.as_chunks::<4>().0.iter().enumerate() {
            let word = u32::from_le_bytes(*chunk);
            self.mov_m32_rax_disp_imm32((i * 4) as u32, word);
        }
        self.mov_m32_rax_disp_imm32(0x10, 0);
        self.mov_m32_rax_disp_imm32(0x14, 0);

        self.mov_rax_imm64(lapic_base);
        self.mov_m32_rax_disp_imm32(0x310, 1 << 24);
        self.mov_m32_rax_disp_imm32(0x300, 0x0000_4500); // INIT assert
        self.mov_m32_rax_disp_imm32(0x310, 1 << 24);
        self.mov_m32_rax_disp_imm32(0x300, 0x0000_4600 | sipi_vec); // SIPI

        self.mov_rdx_imm64(ap_code_addr + 0x10);
        let wait_ap = self.pos();
        self.cmp_m64_rdx_imm8(0);
        self.je_back(wait_ap);
    }
}

pub(crate) fn query_irq_line(slot: u32) -> Option<u32> {
    let kvm = match Kvm::open() {
        Ok(kvm) => kvm,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping Vivid KVM test: /dev/kvm is not available on this host");
            return None;
        }
        Err(err) => panic!("unexpected Kvm::open() error: {err:?}"),
    };
    let probe = X86_64::build(&kvm, &X86_64VmConfig::default(), &[X86_64VcpuConfig])
        .expect("probe X86_64::build");
    Some(X86_64::irq_line(&probe.irqchip, slot).expect("IRQ line for slot"))
}

pub(crate) fn query_blk_irq_line() -> Option<u32> {
    query_irq_line(1)
}

pub(crate) fn init_identity_page_tables(
    seg: &mut [u8],
    pml4_off: usize,
    pdpt_off: usize,
    pd0_off: usize,
    pd3_off: usize,
    seg_base: u64,
) {
    const PAGE_PRESENT_RW: u64 = 0x3;
    const PAGE_2M_RAM: u64 = 0x83; // PRESENT | RW | PSE
    const PAGE_2M_MMIO: u64 = 0x93; // PRESENT | RW | PSE | PCD

    let pdpt_addr = seg_base + pdpt_off as u64;
    let pd0_addr = seg_base + pd0_off as u64;
    let pd3_addr = seg_base + pd3_off as u64;

    seg[pml4_off..pml4_off + 8].copy_from_slice(&(pdpt_addr | PAGE_PRESENT_RW).to_le_bytes());
    seg[pdpt_off..pdpt_off + 8].copy_from_slice(&(pd0_addr | PAGE_PRESENT_RW).to_le_bytes());
    seg[pdpt_off + 3 * 8..pdpt_off + 4 * 8]
        .copy_from_slice(&(pd3_addr | PAGE_PRESENT_RW).to_le_bytes());
    for i in 0u64..512 {
        let entry0 = (i * (2 * 1024 * 1024)) | PAGE_2M_RAM;
        let off0 = pd0_off + (i as usize) * 8;
        seg[off0..off0 + 8].copy_from_slice(&entry0.to_le_bytes());

        let entry3 = (0xc000_0000u64 + i * (2 * 1024 * 1024)) | PAGE_2M_MMIO;
        let off3 = pd3_off + (i as usize) * 8;
        seg[off3..off3 + 8].copy_from_slice(&entry3.to_le_bytes());
    }
}

pub(crate) fn install_idt_gate(
    seg: &mut [u8],
    idt_off: usize,
    idtr_off: usize,
    idt_addr: u64,
    vector: u8,
    isr_addr: u64,
) {
    let idt_entry_off = idt_off + usize::from(vector) * 16;
    seg[idt_entry_off..idt_entry_off + 2].copy_from_slice(&(isr_addr as u16).to_le_bytes());
    seg[idt_entry_off + 2..idt_entry_off + 4].copy_from_slice(&0x0010u16.to_le_bytes());
    seg[idt_entry_off + 4] = 0;
    seg[idt_entry_off + 5] = 0x8e; // Present | DPL=0 | 64-bit Interrupt Gate
    seg[idt_entry_off + 6..idt_entry_off + 8]
        .copy_from_slice(&((isr_addr >> 16) as u16).to_le_bytes());
    seg[idt_entry_off + 8..idt_entry_off + 12]
        .copy_from_slice(&((isr_addr >> 32) as u32).to_le_bytes());

    seg[idtr_off..idtr_off + 2].copy_from_slice(&((256 * 16 - 1) as u16).to_le_bytes());
    seg[idtr_off + 2..idtr_off + 10].copy_from_slice(&idt_addr.to_le_bytes());
}

pub(crate) fn write_vq_desc(
    seg: &mut [u8],
    desc_off: usize,
    index: usize,
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
) {
    let off = desc_off + index * 16;
    seg[off..off + 8].copy_from_slice(&addr.to_le_bytes());
    seg[off + 8..off + 12].copy_from_slice(&len.to_le_bytes());
    seg[off + 12..off + 14].copy_from_slice(&flags.to_le_bytes());
    seg[off + 14..off + 16].copy_from_slice(&next.to_le_bytes());
}

pub(crate) fn read_guest_u64(machine: &X86_64Machine, addr: u64) -> u64 {
    let mut buf = [0u8; 8];
    machine
        .read_guest_memory(GuestAddress(addr), &mut buf)
        .expect("read_guest_memory u64");
    u64::from_le_bytes(buf)
}

pub(crate) fn read_guest_u16(machine: &X86_64Machine, addr: u64) -> u16 {
    let mut buf = [0u8; 2];
    machine
        .read_guest_memory(GuestAddress(addr), &mut buf)
        .expect("read_guest_memory u16");
    u16::from_le_bytes(buf)
}

pub(crate) fn build_two_vcpu_spinner_elf(bsp_counter_addr: u64, ap_code_addr: u64) -> Vec<u8> {
    const SEG_BASE: u64 = 0x20_0000;
    const SEG_LEN: usize = 0x6000;
    const CODE_OFF: usize = 0x0000;
    const PML4_OFF: usize = 0x1000;
    const PDPT_OFF: usize = 0x2000;
    const PD0_OFF: usize = 0x3000;
    const PD3_OFF: usize = 0x4000;

    let mut seg = vec![0u8; SEG_LEN];
    init_identity_page_tables(&mut seg, PML4_OFF, PDPT_OFF, PD0_OFF, PD3_OFF, SEG_BASE);

    let lapic_base = u64::from(LAPIC_ADDR);
    let mut code = Asm64::new();
    code.mov_rax_imm64(SEG_BASE + PML4_OFF as u64);
    code.mov_cr3_rax();
    code.mov_rax_imm64(lapic_base);
    code.mov_m32_rax_disp_imm32(0xf0, 0x1ff);
    code.emit_start_ap1_counter(lapic_base, ap_code_addr);

    code.mov_rax_imm64(bsp_counter_addr);
    let spin = code.pos();
    code.inc_m64_rax();
    code.jmp_back(spin);
    assert!(code.0.len() <= 0x1000);
    seg[CODE_OFF..CODE_OFF + code.0.len()].copy_from_slice(&code.0);

    build_elf64(
        SEG_BASE + CODE_OFF as u64,
        &[ElfPhdrSpec {
            p_offset: 0x200,
            p_paddr: SEG_BASE,
            p_filesz: seg.len() as u64,
            p_memsz: seg.len() as u64,
        }],
        &[(0x200, &seg)],
    )
}

pub(crate) fn write_all_console_input(machine: &X86_64Machine, bytes: &[u8], deadline: Instant) {
    let mut sent = 0usize;
    while sent < bytes.len() {
        let n = machine.write_console_input(&bytes[sent..]);
        if n > 0 {
            sent += n;
        } else {
            assert!(
                Instant::now() < deadline,
                "timed out queuing console input after {sent}/{} bytes",
                bytes.len()
            );
            thread::sleep(Duration::from_millis(1));
        }
    }
}

pub(crate) fn wait_console_after(
    machine: &X86_64Machine,
    marker: &[u8],
    needle: &[u8],
    deadline: Instant,
) -> bool {
    let out = machine.console_output();
    loop {
        let snap = out.snapshot();
        if let Some(pos) = snap.windows(marker.len()).position(|w| w == marker) {
            let tail = &snap[pos + marker.len()..];
            if tail.windows(needle.len()).any(|w| w == needle) {
                return true;
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

pub(crate) fn guest_failure(mut machine: X86_64Machine, what: &str) -> ! {
    let hvc = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
    let ser = String::from_utf8_lossy(&machine.serial_output().snapshot()).into_owned();
    let exit = machine.stop();
    panic!("{what} (exit={exit:?})\n--- hvc0 ---\n{hvc}\n--- ttyS0 ---\n{ser}");
}

/// Boots the Linux fixture on `rootfs_file` with a shell on `hvc0`, types `script`, waits
/// for `done` in the shell's output, reboots, and returns everything the console printed.
pub(crate) fn run_guest_script(
    vmlinux_path: &Path,
    rootfs_file: File,
    extra_cmdline: &str,
    script: &str,
    done: &[u8],
) -> String {
    let extra = ExtraDevices::default();
    run_guest_script_with(
        vmlinux_path,
        rootfs_file,
        extra,
        extra_cmdline,
        script,
        done,
    )
}

pub(crate) fn file_disk(file: File, read_only: bool) -> Block<Box<dyn BlockBackend>> {
    let backend = FileBlockBackend::new(file).expect("FileBlockBackend::new");
    Block::new(Box::new(backend) as Box<dyn BlockBackend>, read_only, 256).expect("Block::new")
}

/// Creates `path` as a zero-filled disk of `sectors` sectors with `line` at each of
/// `marked` sectors, for a guest to read back.
pub(crate) fn create_marked_disk(path: &Path, sectors: u64, marked: &[(u64, &str)]) {
    let file = File::create_new(path).expect("create disk file");
    file.set_len(sectors * 512).expect("size disk file");
    for &(sector, line) in marked {
        file.write_all_at(line.as_bytes(), sector * 512)
            .expect("write disk marker");
    }
}

pub(crate) fn open_disk(path: &Path, writable: bool) -> File {
    OpenOptions::new()
        .read(true)
        .write(writable)
        .open(path)
        .expect("open disk file")
}

/// The text at the start of `sector`, up to its first NUL.
pub(crate) fn disk_line(path: &Path, sector: u64) -> String {
    let mut buf = [0u8; 512];
    open_disk(path, false)
        .read_exact_at(&mut buf, sector * 512)
        .expect("read disk sector");
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// As [`run_guest_script`], with `extra` attached after the root disk.
pub(crate) fn run_guest_script_with(
    vmlinux_path: &Path,
    rootfs_file: File,
    extra: ExtraDevices,
    extra_cmdline: &str,
    script: &str,
    done: &[u8],
) -> String {
    let then = |_: &X86_64Machine| {};
    run_guest_script_then(
        vmlinux_path,
        rootfs_file,
        extra,
        extra_cmdline,
        script,
        done,
        then,
    )
}

/// As [`run_guest_script_with`], calling `then` on the machine between the script's end
/// and the reboot.
pub(crate) fn run_guest_script_then(
    vmlinux_path: &Path,
    rootfs_file: File,
    extra: ExtraDevices,
    extra_cmdline: &str,
    script: &str,
    done: &[u8],
    then: impl FnOnce(&X86_64Machine),
) -> String {
    let block = file_disk(rootfs_file, false);
    let mut kernel = File::open(vmlinux_path).expect("open vmlinux");

    let t0 = Instant::now();
    let mut machine = X86_64Machine::start(
        MachineConfig {
            ram_bytes: GUEST_RAM_BYTES,
            vcpus: 1,
            initrd: None,
            extra_cmdline: format!("init=/sbin/vivid-init {extra_cmdline}"),
            console: ConsoleConfig {
                output_capacity: 64 * 1024,
                input_capacity: 4096,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: Some(block),
            output_capacity: 0,
            agent_channel: None,
            extra,
        },
        &mut kernel,
    )
    .expect("X86_64Machine::start (guest script)");

    if !machine.wait_console(b"VIVID-FIXTURE-READY", t0 + BOOT_DEADLINE) {
        guest_failure(machine, "guest did not print VIVID-FIXTURE-READY");
    }
    let deadline = Instant::now() + BOOT_DEADLINE;
    if !wait_console_after(&machine, b"VIVID-FIXTURE-READY", b"# ", deadline) {
        guest_failure(machine, "guest shell prompt did not appear");
    }
    write_all_console_input(&machine, script.as_bytes(), deadline);
    if !machine.wait_console(done, deadline) {
        guest_failure(machine, "guest script did not finish");
    }
    then(&machine);
    let reset_deadline = Instant::now() + RESET_DEADLINE;
    write_all_console_input(&machine, b"reboot -f\n", reset_deadline);
    if machine.wait_exit(reset_deadline) != Some(MachineExit::Reset) {
        guest_failure(machine, "reboot -f did not reset the machine");
    }
    let text = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
    machine.stop();
    text
}

/// The read-only-compatible feature word of an ext4 image's superblock.
pub(crate) fn ext4_ro_compat_features(image: &File) -> u32 {
    let mut word = [0u8; 4];
    image
        .read_exact_at(&mut word, 1024 + 0x64)
        .expect("read the feature word");
    u32::from_le_bytes(word)
}

pub(crate) struct SliceBlockBackend {
    pub(crate) disk: Arc<Vec<u8>>,
}

impl BlockBackend for SliceBlockBackend {
    fn len(&self) -> u64 {
        self.disk.len() as u64
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let start = usize::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
        let end = start
            .checked_add(buf.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "range overflow"))?;
        let src = self
            .disk
            .get(start..end)
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "short disk"))?;
        buf.copy_from_slice(src);
        Ok(())
    }

    fn write_at(&self, _offset: u64, _buf: &[u8]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "read-only disk",
        ))
    }

    fn flush(&self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) struct CountingReader<'a> {
    pub(crate) inner: Cursor<&'a [u8]>,
    pub(crate) bytes_read: usize,
}

impl<'a> CountingReader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self {
            inner: Cursor::new(bytes),
            bytes_read: 0,
        }
    }
}

impl io::Read for CountingReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.bytes_read += n;
        Ok(n)
    }
}

pub(crate) fn snapshot_section_bounds(blob: &[u8]) -> [(usize, usize); 5] {
    assert!(blob.len() >= 44, "snapshot header too short");
    let mut pos = 44usize;
    let mut bounds = [(0usize, 0usize); 5];
    for slot in &mut bounds {
        let len = u32::from_le_bytes(blob[pos..pos + 4].try_into().expect("u32")) as usize;
        let start = pos + 4;
        let end = start + len;
        assert!(end <= blob.len(), "section exceeds snapshot blob");
        *slot = (start, end);
        pos = end;
    }
    assert_eq!(pos, blob.len(), "snapshot has unexpected trailing bytes");
    bounds
}

pub(crate) fn read_self_rss_bytes() -> u64 {
    let statm = fs::read_to_string("/proc/self/statm").expect("read /proc/self/statm");
    let rss_pages: u64 = statm
        .split_whitespace()
        .nth(1)
        .expect("statm rss field")
        .parse()
        .expect("parse statm rss");
    rss_pages * 4096
}

pub(crate) fn make_pattern_disk(num_sectors: usize) -> Vec<u8> {
    let mut disk = vec![0u8; num_sectors * 512];
    for sec in 0..num_sectors {
        for b in 0..512 {
            disk[sec * 512 + b] = ((sec * 37 + b * 13 + 7) & 0xff) as u8;
        }
    }
    disk
}

pub(crate) fn sector_sum64(sector: &[u8]) -> u64 {
    assert_eq!(sector.len(), 512);
    let mut sum = 0u64;
    for chunk in sector.as_chunks::<8>().0 {
        sum = sum.wrapping_add(u64::from_le_bytes(*chunk));
    }
    sum
}

pub(crate) fn make_block(
    disk: &Arc<Vec<u8>>,
    read_only: bool,
    queue_size: u16,
) -> Block<Box<dyn BlockBackend>> {
    Block::new(
        Box::new(SliceBlockBackend {
            disk: Arc::clone(disk),
        }) as Box<dyn BlockBackend>,
        read_only,
        queue_size,
    )
    .expect("Block::new")
}

pub(crate) fn spinner_config() -> MachineConfig {
    MachineConfig {
        ram_bytes: MIN_RAM_BYTES,
        vcpus: 2,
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
    }
}
